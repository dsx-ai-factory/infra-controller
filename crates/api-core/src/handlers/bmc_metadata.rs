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
use ::rpc::forge as rpc;
use bmc_drivers::CatalogError;
use bmc_platform::{ConsoleSpec, EscapeSeq};
use bmc_runtime::{DriverConnector, ExploredConsoleSpecError};
use carbide_secrets::credentials::{
    BmcCredentialType, CredentialKey, CredentialReader, Credentials,
};
use sqlx::PgPool;

use crate::CarbideError;
use crate::api::{Api, log_request_data};
use crate::handlers::bmc_endpoint_explorer::validate_and_complete_bmc_endpoint_request;

pub(crate) async fn get(
    api: &Api,
    request: tonic::Request<rpc::BmcMetaDataGetRequest>,
) -> Result<tonic::Response<rpc::BmcMetaDataGetResponse>, tonic::Status> {
    log_request_data(&request);
    let request = request.into_inner();

    let response = get_inner(
        request,
        &api.database_connection,
        api.credential_manager.as_ref(),
        api.driver_connector.as_deref(),
    )
    .await?;

    Ok(response.into())
}

/// This is a separate function so it can be called from redfish_apply_action to build a custom BMC
/// client.
pub(super) async fn get_inner(
    request: rpc::BmcMetaDataGetRequest,
    pool: &PgPool,
    credential_reader: &dyn CredentialReader,
    driver_connector: Option<&DriverConnector>,
) -> Result<rpc::BmcMetaDataGetResponse, CarbideError> {
    let (bmc_endpoint_request, _) = validate_and_complete_bmc_endpoint_request(
        pool,
        request.bmc_endpoint_request,
        request.machine_id,
    )
    .await?;

    let bmc_mac_address: mac_address::MacAddress = bmc_endpoint_request
        .mac_address
        .ok_or_else(|| CarbideError::NotFoundError {
            kind: "bmc_metadata",
            id: format!(
                "MachineId: {}, IP: {}",
                request
                    .machine_id
                    .as_ref()
                    .map(ToString::to_string)
                    .unwrap_or_default(),
                bmc_endpoint_request.ip_address
            ),
        })?
        .parse()
        .map_err(|e| {
            let e = format!(
                "The MAC address resolved for MachineId {}, IP {} is not valid: {e}",
                request
                    .machine_id
                    .as_ref()
                    .map(ToString::to_string)
                    .unwrap_or_default(),
                bmc_endpoint_request.ip_address
            );
            tracing::error!(error = %e, "Invalid BMC MAC address");
            CarbideError::internal(e)
        })?;

    let credentials = credential_reader
        .get_credentials(&CredentialKey::BmcCredentials {
            credential_type: BmcCredentialType::BmcRoot { bmc_mac_address },
        })
        .await
        .map_err(|e| CarbideError::internal(e.to_string()))?
        .ok_or_else(|| CarbideError::internal("missing credentials".to_string()))?;

    let ip_address = bmc_endpoint_request.ip_address.parse().map_err(|_| {
        CarbideError::internal("internal error: stored IP address is invalid".to_string())
    })?;
    let explored_metadata =
        db::explored_endpoints::lookup_bmc_metadata_by_ip(ip_address, pool).await?;
    let console_spec = match driver_connector {
        Some(driver_connector) => {
            let report = db::explored_endpoints::find_report_by_ip(pool, ip_address).await?;
            let spec = resolve_console_spec(driver_connector, ip_address, report.as_ref())?;
            Some(console_spec_to_proto(spec))
        }
        None => None,
    };

    let (username, password) = match credentials {
        Credentials::UsernamePassword { username, password } => (username, password),
    };

    Ok(rpc::BmcMetaDataGetResponse {
        ip: bmc_endpoint_request.ip_address,
        port: None,
        ssh_port: None,
        serial_console_ssh_port: explored_metadata.serial_console_ssh_port.map(u32::from),
        serial_console_ipmi_port: explored_metadata.serial_console_ipmi_port.map(u32::from),
        ipmi_port: explored_metadata.ipmi_port.map(u32::from),
        mac: bmc_mac_address.to_string(),
        user: username,
        password,
        vendor: explored_metadata.vendor,
        console_spec,
    })
}

fn resolve_console_spec(
    driver_connector: &DriverConnector,
    ip_address: std::net::IpAddr,
    report: Option<&model::site_explorer::EndpointExplorationReport>,
) -> Result<ConsoleSpec, CarbideError> {
    let Some(report) = report else {
        return Ok(ConsoleSpec::None {
            reason: format!("BMC {ip_address} has no explored endpoint to select console drivers"),
        });
    };
    match driver_connector.console_spec(report) {
        Ok(spec) => Ok(spec),
        Err(
            error @ (ExploredConsoleSpecError::NoServiceRoot
            | ExploredConsoleSpecError::Catalog(CatalogError::Unsupported { .. })),
        ) => Ok(ConsoleSpec::None {
            reason: error.to_string(),
        }),
        Err(error) => Err(CarbideError::internal(error.to_string())),
    }
}

fn console_spec_to_proto(spec: ConsoleSpec) -> rpc::ConsoleSpec {
    let transport = match spec {
        ConsoleSpec::SshShell(shell) => {
            rpc::console_spec::Transport::SshShell(rpc::SshShellConsoleSpec {
                port: u32::from(shell.port.get()),
                activate: shell.activate.as_slice().to_vec(),
                fallback: shell.fallback.map(|fallback| rpc::ConsoleFallback {
                    trigger: fallback.trigger().to_vec(),
                    commands: fallback.commands().map(ToOwned::to_owned).collect(),
                }),
                prompt: shell.prompt.as_slice().to_vec(),
                escape_filter: escape_seq_to_proto(shell.escape_filter),
            })
        }
        ConsoleSpec::SshDirect { port } => {
            rpc::console_spec::Transport::SshDirect(rpc::SshDirectConsoleSpec {
                port: u32::from(port.get()),
            })
        }
        ConsoleSpec::IpmiSol {
            port,
            escape_filter,
        } => rpc::console_spec::Transport::IpmiSol(rpc::IpmiSolConsoleSpec {
            port: u32::from(port.get()),
            escape_filter: escape_seq_to_proto(escape_filter),
        }),
        ConsoleSpec::None { reason } => {
            rpc::console_spec::Transport::None(rpc::NoConsoleSpec { reason })
        }
    };
    rpc::ConsoleSpec {
        transport: Some(transport),
    }
}

fn escape_seq_to_proto(escape: EscapeSeq) -> Option<rpc::ConsoleEscapeSequence> {
    let sequence = match escape {
        EscapeSeq::None => return None,
        EscapeSeq::Single(byte) => rpc::console_escape_sequence::Sequence::Single(u32::from(byte)),
        EscapeSeq::Pair { lead, trailing } => {
            rpc::console_escape_sequence::Sequence::Pair(rpc::ConsoleEscapePair {
                lead: u32::from(lead),
                trailing: trailing.as_slice().to_vec(),
            })
        }
    };
    Some(rpc::ConsoleEscapeSequence {
        sequence: Some(sequence),
    })
}

#[cfg(test)]
mod tests {
    use std::net::{IpAddr, Ipv4Addr};
    use std::sync::Arc;

    use arc_swap::ArcSwap;
    use bmc_runtime::{DriverConnector, DriverPools};
    use carbide_redfish::nv_redfish::new_pool;
    use carbide_secrets::test_support::credentials::TestCredentialManager;
    use model::site_explorer::{EndpointExplorationReport, ServiceRoot};

    use super::*;

    fn test_driver_connector() -> DriverConnector {
        let pool = new_pool(Arc::new(ArcSwap::from_pointee(None)));
        DriverConnector::new(
            DriverPools {
                routed: pool.clone(),
                direct: pool,
            },
            Arc::new(TestCredentialManager::default()),
            "test",
            bmc_drivers::built_in_rules(),
            carbide_ipmi::test_support(),
            carbide_instrument::Instrumentation::noop(),
        )
        .expect("connector builds")
    }

    #[test]
    fn resolve_console_spec_maps_missing_and_unsupported_endpoints_to_none() {
        let connector = test_driver_connector();
        let ip = IpAddr::V4(Ipv4Addr::new(192, 0, 2, 10));

        assert!(matches!(
            resolve_console_spec(&connector, ip, None).expect("missing report becomes None"),
            ConsoleSpec::None { reason } if reason.contains("192.0.2.10")
        ));
        assert!(matches!(
            resolve_console_spec(&connector, ip, Some(&EndpointExplorationReport::default()))
                .expect("missing service root becomes None"),
            ConsoleSpec::None { .. }
        ));
        let unknown = EndpointExplorationReport {
            service_root: Some(ServiceRoot {
                vendor: Some("UnknownVendor".to_string()),
                ..Default::default()
            }),
            ..Default::default()
        };
        assert!(matches!(
            resolve_console_spec(&connector, ip, Some(&unknown))
                .expect("unsupported console driver becomes None"),
            ConsoleSpec::None { .. }
        ));
        let dell = EndpointExplorationReport {
            service_root: Some(ServiceRoot {
                vendor: Some("Dell".to_string()),
                ..Default::default()
            }),
            ..Default::default()
        };
        assert!(matches!(
            resolve_console_spec(&connector, ip, Some(&dell)).expect("Dell resolves"),
            ConsoleSpec::SshShell(shell) if shell.activate.as_slice() == b"connect com2"
        ));
    }
}
