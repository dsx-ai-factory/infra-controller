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

use api_test_helper::utils::{LOCALHOST_CERTS, TestApiServerArgs};
use api_test_helper::{IntegrationTestEnvironment, utils};
use bmc_mock::mac_address_pool::{MacAddressPool, PoolConfig};
use bmc_mock::{DpuMachineInfo, HardwareType, HostMachineInfo, MachineInfo};
use carbide_instrument::Instrumentation;
use carbide_tls::client_config::ClientCert;
use carbide_uuid::machine::{MachineId, MachineInterfaceId};
use eyre::{ContextCompat, Result, bail};
use mac_address::MacAddress;
use machine_a_tron::BootTpm;
use machine_a_tron::api_client::{ApiClient, ClientApiError, MockDiscoveryData};
use rpc::carbide_api_client::CarbideApiClient;
use rpc::carbide_tls_client::{ApiConfig, CarbideClientConfig};
use rpc::forge::MachineDiscoveryResult;
use rpc::protos::measured_boot::show_measurement_journal_request::Selector;
use rpc::protos::measured_boot::{
    MeasurementMachineStatePb, PromoteMeasurementReportRequest, ShowMeasurementJournalRequest,
    ShowMeasurementReportsForMachineRequest,
};
use tokio_util::sync::CancellationToken;
use tpm_mock::{LabCa, Tpm};

/// With attestation disabled, a TPM-equipped host receives a machine certificate
/// without creating a measurement report.
#[test]
fn mat_discovery_gets_certificate_with_attestation_disabled() -> Result<()> {
    with_mat("api_test_mat_attestation_disabled", false, async |mat| {
        let discovery = mat
            .client
            .discover_machine(&mat.host, mat.discovery_data("firmware1")?)
            .await?;
        let machine_id = discovery
            .machine_id
            .context("discovery returned a machine ID")?;
        assert!(discovery.machine_certificate.is_some());

        let api = &mat.client.0;
        let reports = api
            .show_measurement_reports_for_machine(ShowMeasurementReportsForMachineRequest {
                machine_id: machine_id.to_string(),
            })
            .await?
            .reports;
        assert!(reports.is_empty());
        Ok(())
    })
}

/// Trusting the EK issuer alone must not grant a machine certificate.
/// Approval follows the host and measured firmware across a TPM clear.
/// The same host is denied again when it boots unapproved firmware.
#[test]
fn mat_discovery_enforces_attestation() -> Result<()> {
    with_mat("api_test_mat_attestation_enabled", true, async |mat| {
        let api = &mat.client.0;
        let discovery = mat
            .client
            .discover_machine(&mat.host, mat.discovery_data("firmware1")?)
            .await;
        let machine_id = expect_attestation_denied(discovery)?;

        let ca_status = api.tpm_add_ca_cert(mat.ca_cert.clone()).await?;
        assert_eq!(ca_status.matched_ek_certs, 1);

        let discovery = mat
            .client
            .discover_machine(&mat.host, mat.discovery_data("firmware1")?)
            .await;
        assert_eq!(expect_attestation_denied(discovery)?, machine_id);

        let reports = api
            .show_measurement_reports_for_machine(ShowMeasurementReportsForMachineRequest {
                machine_id: machine_id.to_string(),
            })
            .await?
            .reports;
        let [report] = reports.as_slice() else {
            bail!("expected one measurement report from the verified quote");
        };
        assert_eq!(report.values.len(), 12);
        let report_id = report.report_id.context("report has an ID")?;
        api.promote_measurement_report(PromoteMeasurementReportRequest {
            report_id: Some(report_id),
            ..Default::default()
        })
        .await?;

        // The old AK can no longer activate Core's challenge. A fresh AK must
        // still authenticate the same host against the already approved report.
        let before_clear = mat.discovery_data("firmware1")?;
        mat.tpm.clear();
        let Err(ClientApiError::Tpm(error)) =
            mat.client.discover_machine(&mat.host, before_clear).await
        else {
            bail!("expected the cleared attestation key to be unusable");
        };
        assert!(matches!(
            error.downcast_ref::<tpm_mock::Error>(),
            Some(tpm_mock::Error::AttestationKeyCleared)
        ));

        let discovery = mat
            .client
            .discover_machine(&mat.host, mat.discovery_data("firmware1")?)
            .await?;
        assert_eq!(discovery.machine_id, Some(machine_id));
        assert!(discovery.machine_certificate.is_some());
        let journal_request = ShowMeasurementJournalRequest {
            selector: Some(Selector::LatestForMachineId(machine_id.to_string())),
        };
        let journal = api
            .show_measurement_journal(journal_request.clone())
            .await?
            .journal
            .context("response has a measurement journal")?;
        assert_eq!(journal.report_id, Some(report_id));
        assert_eq!(journal.state(), MeasurementMachineStatePb::Measured);

        let discovery = mat
            .client
            .discover_machine(&mat.host, mat.discovery_data("firmware2")?)
            .await;
        assert_eq!(expect_attestation_denied(discovery)?, machine_id);
        let journal = api
            .show_measurement_journal(journal_request)
            .await?
            .journal
            .context("response has a measurement journal")?;
        assert_ne!(
            journal.report_id.context("changed report has an ID")?,
            report_id
        );
        assert_eq!(journal.state(), MeasurementMachineStatePb::PendingBundle);
        Ok(())
    })
}

struct MatDiscovery {
    client: ApiClient,
    host: MachineInfo,
    machine_interface_id: MachineInterfaceId,
    tpm: Tpm,
    ca_cert: Vec<u8>,
}

impl MatDiscovery {
    fn discovery_data(&self, measurement: &str) -> Result<MockDiscoveryData> {
        Ok(MockDiscoveryData {
            machine_interface_id: self.machine_interface_id,
            tpm_ek_certificate: None,
            tpm: Some(BootTpm::new(&self.tpm, measurement)?),
        })
    }
}

fn expect_attestation_denied(
    discovery: Result<MachineDiscoveryResult, ClientApiError>,
) -> Result<MachineId> {
    match discovery {
        Err(ClientApiError::AttestationDenied(machine_id)) => Ok(machine_id),
        Err(error) => Err(error.into()),
        Ok(_) => Err(eyre::eyre!(
            "unapproved discovery returned a machine certificate"
        )),
    }
}

fn with_mat(
    database: &str,
    attestation_enabled: bool,
    check: impl AsyncFnOnce(&MatDiscovery) -> Result<()>,
) -> Result<()> {
    let runtime = utils::api_server_runtime_builder().build()?;
    runtime.block_on(async {
        let Some(mut env) = IntegrationTestEnvironment::try_from_environment(1, database).await?
        else {
            return Ok(());
        };

        let directory = temp_dir::TempDir::with_prefix("mat-attestation")?;
        let firmware_directory = directory.path().join("firmware");
        tokio::fs::create_dir(&firmware_directory).await?;
        let overrides = toml::from_str(&format!(
            "attestation_enabled = {attestation_enabled}\n[site_explorer]\nenabled = false\ncreate_machines = false"
        ))?;
        let cancellation = CancellationToken::new();
        let server = utils::start_api_server_with_config(
            &mut env,
            TestApiServerArgs {
                bmc_proxy: None,
                firmware_directory,
                addr_index: 0,
                put_dev_bin_in_path: false,
                insecure_discovery: true,
            },
            cancellation.clone(),
            overrides,
        )
        .await?;

        let result = async {
            let mat = prepare_mat(&env).await?;
            check(&mat).await
        }
        .await;
        cancellation.cancel();
        let shutdown = server.wait().await;
        env.db_pool.close().await;
        result?;
        shutdown
    })
}

async fn prepare_mat(env: &IntegrationTestEnvironment) -> Result<MatDiscovery> {
    let certs = &*LOCALHOST_CERTS;
    let client_config = CarbideClientConfig::new(
        certs.ca_cert.to_string_lossy().into_owned(),
        Some(ClientCert {
            cert_path: certs.client_cert.to_string_lossy().into_owned(),
            key_path: certs.client_key.to_string_lossy().into_owned(),
        }),
    );
    let url = format!("https://{}", env.carbide_api_addrs[0]);
    let api_config = ApiConfig::new(&url, &client_config);
    let client = ApiClient::new(
        CarbideApiClient::new(&api_config, Instrumentation::noop()),
        &client_config,
    );

    let hw_type = HardwareType::DellPowerEdgeR750;
    let pool_config = PoolConfig::new(MacAddress::new([2, 0, 0, 0, 0, 0]), 16)?;
    let mut mac_pool = MacAddressPool::new_pool(pool_config);
    let dpu = DpuMachineInfo::new(hw_type, &mut mac_pool, Default::default());
    let host_mac = dpu.host_mac_address;
    let dpu_dhcp = client
        .discover_dhcp(
            dpu.oob_mac_address,
            "172.20.1.1".into(),
            None,
            Some("NVIDIA/BF/OOB"),
        )
        .await?;
    let host = HostMachineInfo::new(hw_type, vec![dpu.clone()], &mut mac_pool, pool_config);
    let ca = LabCa::generate()?;
    let ek = Arc::new(ca.issue_ek(&host.bmc_mac_address.to_string())?);
    // DPU discovery creates the predicted host and its admin interface.
    client
        .discover_machine(
            &MachineInfo::Dpu(dpu),
            MockDiscoveryData {
                machine_interface_id: dpu_dhcp
                    .machine_interface_id
                    .context("DPU DHCP response has an interface ID")?,
                tpm_ek_certificate: None,
                tpm: None,
            },
        )
        .await?;
    let interfaces = db::machine_interface::find_by_mac_address(&env.db_pool, host_mac).await?;
    let [host_interface] = interfaces.as_slice() else {
        bail!("expected one admin interface for host MAC {host_mac}");
    };
    Ok(MatDiscovery {
        client,
        host: MachineInfo::Host(host),
        machine_interface_id: host_interface.id,
        tpm: Tpm::new(ek),
        ca_cert: ca.certificate_der().to_vec(),
    })
}
