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

use std::fs;
use std::path::{Path, PathBuf};
use std::sync::Arc;

use axum::body::{Body, to_bytes};
use axum::http::{Request, StatusCode, header};
use tower::ServiceExt;
use tpm_mock::LabCa;

use super::MachineATron;
use super::tests::records_context;
use crate::{
    CaCertificate, ControlState, DeviceStatusConfig, EkCertificate, MachineATronContext,
    PersistedDevice, SimulatorLifecycle, TpmConfig, append_control_routes,
};

fn tpm_context(dir: Option<&Path>, ca_key_path: Option<PathBuf>) -> Arc<MachineATronContext> {
    let mut context = records_context(dir);
    Arc::get_mut(&mut context).unwrap().app_config.tpm = Some(TpmConfig {
        measurement: "firmware1".into(),
        ca_key_path,
    });
    context
}

struct MatSnapshot {
    devices: Vec<PersistedDevice>,
    ca_certificate: Option<CaCertificate>,
}

impl MatSnapshot {
    async fn load(context: Arc<MachineATronContext>) -> eyre::Result<Self> {
        let (simulators, _) = MachineATron::new(context).make_devices(true).await?;
        let control_state = ControlState::new(
            simulators.clone(),
            DeviceStatusConfig::new(1266),
            "mat-test".into(),
        );
        let devices = simulators
            .devices()
            .iter()
            .map(|device| {
                let snapshot = device.persisted();
                device.abort();
                snapshot
            })
            .collect();
        let response = append_control_routes(None, control_state)
            .oneshot(Request::get("/tpm/ca").body(Body::empty())?)
            .await?;
        let ca_certificate = if response.status() == StatusCode::NOT_FOUND {
            assert!(to_bytes(response.into_body(), usize::MAX).await?.is_empty());
            None
        } else {
            assert_eq!(response.status(), StatusCode::OK);
            assert_eq!(
                response.headers()[header::CONTENT_TYPE],
                "application/pkix-cert"
            );
            let der = to_bytes(response.into_body(), usize::MAX).await?;
            assert!(!der.is_empty());
            Some(Vec::from(der).into())
        };
        Ok(Self {
            devices,
            ca_certificate,
        })
    }
}

#[tokio::test]
async fn tpm_ca_is_available_without_persistence() -> eyre::Result<()> {
    let snapshot = MatSnapshot::load(tpm_context(None, None)).await?;
    assert!(snapshot.ca_certificate.is_some());
    Ok(())
}

#[tokio::test]
async fn tpm_identity_and_issuer_survive_snapshot_restore() -> eyre::Result<()> {
    let workspace = tempfile::tempdir()?;
    let context = tpm_context(Some(workspace.path()), None);
    let original = MatSnapshot::load(context.clone()).await?;
    let issuer = original
        .ca_certificate
        .as_ref()
        .expect("TPM-enabled MAT serves the issuer certificate");
    assert_eq!(original.devices.len(), 2);
    assert_ne!(
        original.devices[0].tpm_ek_certificate,
        original.devices[1].tpm_ek_certificate
    );
    context
        .app_config
        .write_persisted_devices(&original.devices)?;
    let machines_dir = workspace.path().join("machines");
    let saved: serde_json::Value =
        serde_json::from_slice(&fs::read(machines_dir.join("config.json"))?)?;
    let certificate = original.devices[0].tpm_ek_certificate.as_ref().unwrap();
    assert_eq!(
        saved[0]["tpm_ek_certificate"],
        serde_json::to_value(certificate.as_ref())?
    );
    assert!(saved[0]["tpm_ek_private_key"].is_array());
    let saved_ca: serde_json::Value =
        serde_json::from_reader(fs::File::open(workspace.path().join("tpm-ca.json"))?)?;
    assert_eq!(
        saved_ca["certificate"],
        serde_json::to_value(issuer.as_ref())?
    );
    assert!(saved_ca["private_key"].is_array());

    // Running without [tpm] must preserve the saved EK for the next enabled run.
    let disabled = MatSnapshot::load(records_context(Some(workspace.path()))).await?;
    assert!(disabled.ca_certificate.is_none());
    context
        .app_config
        .write_persisted_devices(&disabled.devices)?;
    let restored = MatSnapshot::load(tpm_context(Some(workspace.path()), None)).await?;
    assert_eq!(restored.devices.len(), original.devices.len());
    for (before, after) in original.devices.iter().zip(&restored.devices) {
        assert_eq!(before.mat_id, after.mat_id);
        assert!(before.tpm_ek_certificate.is_some());
        assert_eq!(before.tpm_ek_certificate, after.tpm_ek_certificate);
        assert!(before.tpm_ek_private_key.is_some());
        assert!(after.tpm_ek_private_key.is_some());
    }
    assert_eq!(restored.ca_certificate.as_ref(), Some(issuer));
    assert!(!workspace.path().join("ca.der").try_exists()?);

    let files = fs::read_dir(machines_dir)?
        .map(|entry| entry.map(|entry| entry.file_name()))
        .collect::<std::io::Result<Vec<_>>>()?;
    assert_eq!(files, ["config.json"]);
    Ok(())
}

#[tokio::test]
async fn tpm_shared_ca_key_issues_distinct_eks() -> eyre::Result<()> {
    let workspace = tempfile::tempdir()?;
    let key_path = workspace.path().join("shared-ca-key.der");
    let generated_ca = LabCa::generate()?;
    let key = generated_ca.private_key_der();
    bmc_mock::persistence::atomic_write(&key_path, key.secret_pkcs8_der())?;
    let ca = LabCa::from_key_der(&key)?;

    let first_dir = workspace.path().join("first");
    let second_dir = workspace.path().join("second");
    let first = tpm_context(Some(&first_dir), Some(key_path.clone()));
    let second = tpm_context(Some(&second_dir), Some(key_path));
    let first_snapshot = MatSnapshot::load(first.clone()).await?;
    let second_snapshot = MatSnapshot::load(second.clone()).await?;
    let first_issuer = first_snapshot.ca_certificate.as_ref().unwrap();
    assert_eq!(first_issuer.as_ref(), ca.certificate_der().as_ref());
    assert_eq!(
        second_snapshot.ca_certificate,
        first_snapshot.ca_certificate
    );
    let first_ek = first_snapshot.devices[0]
        .tpm_ek_private_key
        .as_ref()
        .unwrap();
    let second_ek = second_snapshot.devices[0]
        .tpm_ek_private_key
        .as_ref()
        .unwrap();
    assert!(first_ek.as_der() != second_ek.as_der());
    for snapshot in first_snapshot
        .devices
        .iter()
        .chain(&second_snapshot.devices)
    {
        ca.load_ek(
            &snapshot.bmc_mac_address.to_string(),
            &snapshot.tpm_ek_private_key.as_ref().unwrap().as_der(),
            snapshot.tpm_ek_certificate.as_ref().unwrap().as_der(),
        )?;
    }
    first
        .app_config
        .write_persisted_devices(&first_snapshot.devices)?;
    second
        .app_config
        .write_persisted_devices(&second_snapshot.devices)?;
    for dir in [first_dir, second_dir] {
        let files = fs::read_dir(dir)?
            .map(|entry| entry.map(|entry| entry.file_name()))
            .collect::<std::io::Result<Vec<_>>>()?;
        assert_eq!(files, ["machines"]);
    }
    Ok(())
}

#[tokio::test]
async fn tpm_restore_rejects_an_invalid_ek_certificate() -> eyre::Result<()> {
    let workspace = tempfile::tempdir()?;
    let context = tpm_context(Some(workspace.path()), None);
    let mut snapshot = MatSnapshot::load(context.clone()).await?;
    snapshot.devices[0].tpm_ek_certificate =
        Some(EkCertificate::from(b"invalid EK certificate".to_vec()));
    context
        .app_config
        .write_persisted_devices(&snapshot.devices)?;

    assert!(
        MatSnapshot::load(tpm_context(Some(workspace.path()), None))
            .await
            .is_err()
    );
    Ok(())
}
