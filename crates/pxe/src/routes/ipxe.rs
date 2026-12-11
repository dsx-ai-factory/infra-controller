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

use std::collections::HashMap;
use std::fmt::Display;

use axum::Router;
use axum::extract::State;
use axum::response::IntoResponse;
use axum::routing::get;
use carbide_tls::client_config::ClientCert;
use rpc::carbide_tls_client::CarbideClientConfig;

use crate::common::{AppState, Machine, MachineInterface};
use crate::config::RuntimeConfig;
use crate::metrics::{BootEndpoint, OutcomeReason, PxeBootOutcome, PxeCustomIpxeFetchFailed};
use crate::routes::RpcContext;

enum PxeErrorCode {
    ArchitectureNotFound = 105,
    InterfaceNotFound = 106,
    InstructionsEmpty = 107,
}

fn generate_error_template<D1, D2>(error_str: D1, error_code: D2) -> HashMap<String, String>
where
    D1: Display,
    D2: Display,
{
    HashMap::from([(
        "error".to_string(),
        format!(
            r#"
echo {error_str} ||
exit {error_code} ||
"#,
        ),
    )])
}

async fn whoami(machine: Machine, state: State<AppState>) -> impl IntoResponse {
    let (template_key, template_data) =
        if let Some(instructions) = machine.instructions.discovery_instructions {
            match instructions.machine_interface {
                Some(interface) => {
                    let mut template_data = HashMap::new();
                    template_data.insert("fqdn".to_string(), interface.hostname);
                    template_data.insert("mac_address".to_string(), interface.mac_address);

                    state.instrumentation.emit(PxeBootOutcome {
                        endpoint: BootEndpoint::Whoami,
                        reason: OutcomeReason::Ok,
                    });
                    ("whoami".to_string(), template_data)
                }
                None => {
                    state.instrumentation.emit(PxeBootOutcome {
                        endpoint: BootEndpoint::Whoami,
                        reason: OutcomeReason::InterfaceNotFound,
                    });
                    (
                        "error".to_string(),
                        generate_error_template(
                            "Could not load interface",
                            PxeErrorCode::InterfaceNotFound as isize,
                        ),
                    )
                }
            }
        } else {
            state.instrumentation.emit(PxeBootOutcome {
                endpoint: BootEndpoint::Whoami,
                reason: OutcomeReason::InstructionsEmpty,
            });
            (
                "error".to_string(),
                generate_error_template(
                    "Could not load instructions",
                    PxeErrorCode::InstructionsEmpty as isize,
                ),
            )
        };

    axum_template::Render(template_key, state.engine.clone(), template_data)
}

fn boot_template_data(
    instructions: &str,
    api_url: &str,
    pxe_url: String,
    static_pxe_url_override: Option<&str>,
    config: &RuntimeConfig,
) -> HashMap<String, String> {
    let instructions = instructions
        .replace("[api_url]", api_url)
        .replace("[pxe_url]", &pxe_url);
    let configured_static_url = config.static_pxe_url.as_deref();
    let static_pxe_url = static_pxe_url_override
        .or(configured_static_url)
        .unwrap_or(&config.pxe_url);
    let mut data = HashMap::from([
        ("pxe_url".to_string(), pxe_url),
        ("static_pxe_url".to_string(), static_pxe_url.to_string()),
        ("ipxe".to_string(), instructions),
    ]);
    if static_pxe_url_override.is_some() || configured_static_url.is_some_and(|url| !url.is_empty())
    {
        data.insert(
            "static_pxe_url_override".to_string(),
            static_pxe_url.to_string(),
        );
    }
    data
}

async fn boot(contents: MachineInterface, state: State<AppState>) -> impl IntoResponse {
    let (template_key, template_data) = match contents.architecture {
        Some(arch) => {
            let pxe_response = RpcContext::get_pxe_instructions(
                arch.into(),
                contents.client_ip,
                contents.product,
                &state.runtime_config.internal_api_url,
                &CarbideClientConfig::new(
                    state.runtime_config.forge_root_ca_path.clone(),
                    Some(ClientCert {
                        cert_path: state.runtime_config.server_cert_path.clone(),
                        key_path: state.runtime_config.server_key_path.clone(),
                    }),
                ),
            )
            .await;

            // Use URL overrides from the API if present (for external
            // clients), falling back to global config.
            let (api_url, pxe_url, static_pxe_url_override) = match &pxe_response {
                Ok(resp) => (
                    resp.api_url_override
                        .clone()
                        .unwrap_or_else(|| state.runtime_config.client_facing_api_url.clone()),
                    resp.pxe_url_override
                        .clone()
                        .unwrap_or_else(|| state.runtime_config.pxe_url.clone()),
                    resp.static_pxe_url_override.clone(),
                ),
                Err(_) => (
                    state.runtime_config.client_facing_api_url.clone(),
                    state.runtime_config.pxe_url.clone(),
                    None,
                ),
            };

            // Both branches return a script over HTTP 200, so the HTTP
            // metrics cannot tell them apart. Emit at the branch that chooses
            // the real or fallback script; that keeps each request to one
            // `carbide_pxe_boot_outcomes_total` increment.
            let instructions = match pxe_response {
                Ok(resp) => {
                    state.instrumentation.emit(PxeBootOutcome {
                        endpoint: BootEndpoint::Boot,
                        reason: OutcomeReason::Ok,
                    });
                    resp.pxe_script
                }
                Err(err) => {
                    let instructions = format!(
                        r#"
echo Failed to fetch custom_ipxe: {err} ||
exit 101 ||
"#
                    );
                    state.instrumentation.emit(PxeCustomIpxeFetchFailed {
                        endpoint: BootEndpoint::Boot,
                        reason: OutcomeReason::UpstreamApiError,
                        error: err,
                    });
                    instructions
                }
            };

            (
                "pxe",
                boot_template_data(
                    &instructions,
                    &api_url,
                    pxe_url,
                    static_pxe_url_override.as_deref(),
                    &state.runtime_config,
                ),
            )
        }
        None => {
            // Unreachable in production: the MachineInterface extractor
            // rejects a missing/invalid architecture with a 4xx (and counts
            // it) before this handler runs. Served defensively, uncounted.
            (
                "error",
                generate_error_template(
                    "Architecture not found".to_string(),
                    PxeErrorCode::ArchitectureNotFound as isize,
                ),
            )
        }
    };

    axum_template::Render(template_key, state.engine.clone(), template_data)
}

pub(crate) fn get_router(path_prefix: &str) -> Router<AppState> {
    Router::new()
        .route(
            format!("{}/{}", path_prefix, "whoami").as_str(),
            get(whoami),
        )
        .route(format!("{}/{}", path_prefix, "boot").as_str(), get(boot))
}

#[cfg(test)]
mod tests {
    use carbide_instrument::testing::MetricsCapture;

    use super::*;
    use crate::common::{test_app_state, test_app_state_with_templates};

    #[tokio::test]
    async fn boot_wrapper_supports_old_and_new_core_scout_arguments() {
        let mut state = test_app_state_with_templates();
        state.runtime_config.pxe_url = "http://static.example".to_string();

        const IMAGER: &str = "chain ${base-url}/internal/x86_64/qcow-imager.efi image_url=https://images.example/explicit.qcow2 ||";
        for (scenario, instructions, expected) in [
            (
                "old Core Scout",
                "kernel ${base-url}/internal/x86_64/scout.efi server_uri=[api_url] pxe_uri=[pxe_url] ds=nocloud;s=${scout-cloudinit-url} ||",
                "kernel ${base-url}/internal/x86_64/scout.efi server_uri=https://core.example:1079 pxe_uri=http://pxe.example:8080 ds=nocloud;s=${scout-cloudinit-url} ||",
            ),
            (
                "new Core Scout",
                "kernel ${base-url}/internal/x86_64/scout.efi server_uri=[api_url] pxe_uri=${nico-service-url} ds=nocloud;s=${scout-cloudinit-url} ||",
                "kernel ${base-url}/internal/x86_64/scout.efi server_uri=https://core.example:1079 pxe_uri=${nico-service-url} ds=nocloud;s=${scout-cloudinit-url} ||",
            ),
            ("imager with explicit image URL", IMAGER, IMAGER),
        ] {
            let data = boot_template_data(
                instructions,
                "https://core.example:1079",
                "http://pxe.example:8080".to_string(),
                None,
                &state.runtime_config,
            );
            let response = axum_template::Render("pxe", state.engine.clone(), data).into_response();
            assert_eq!(response.status(), axum::http::StatusCode::OK);
            let body = axum::body::to_bytes(response.into_body(), usize::MAX)
                .await
                .unwrap();
            let script = std::str::from_utf8(&body).unwrap();

            let mut lines = script.lines();
            for command in [
                "set base-url http://static.example/public/blobs/",
                "set nico-service-url http://pxe.example:8080",
                "isset ${nico-discovered-pxe-url} && set nico-service-url ${nico-discovered-pxe-url} ||",
                "isset ${nico-discovered-pxe-url} && set base-url ${nico-service-url}/public/blobs/ ||",
                "set tenant-cloudinit-url ${nico-service-url}/api/v0/cloud-init/tenant/",
                "set dpu-cloudinit-url ${nico-service-url}/api/v0/cloud-init/dpu/",
                "set scout-cloudinit-url ${nico-service-url}/api/v0/cloud-init/scout/",
                "set cloudinit-url ${tenant-cloudinit-url}",
                expected,
            ] {
                assert!(
                    lines.any(|line| line == command),
                    "missing or out of order for {scenario}: {command}\n{script}"
                );
            }
        }
    }

    #[tokio::test]
    async fn static_artifact_selection_preserves_service_discovery() {
        let mut state = test_app_state_with_templates();
        state.runtime_config.pxe_url = "http://pxe.example:8080".to_string();

        for (static_url, per_host_override, expected_static_url, use_discovery) in [
            (
                Some("http://static.example"),
                None,
                "http://static.example",
                false,
            ),
            (
                Some("http://static.example"),
                Some("http://external.example"),
                "http://external.example",
                false,
            ),
            (
                None,
                Some("http://external.example"),
                "http://external.example",
                false,
            ),
            (
                Some("http://pxe.example:8080"),
                None,
                "http://pxe.example:8080",
                false,
            ),
            (None, None, "http://pxe.example:8080", true),
            (Some(""), None, "", true),
        ] {
            state.runtime_config.static_pxe_url = static_url.map(str::to_string);
            let data = boot_template_data(
                "",
                "https://core.example:1079",
                "http://pxe.example:8080".to_string(),
                per_host_override,
                &state.runtime_config,
            );
            let response = axum_template::Render("pxe", state.engine.clone(), data).into_response();
            assert_eq!(response.status(), axum::http::StatusCode::OK);
            let body = axum::body::to_bytes(response.into_body(), usize::MAX)
                .await
                .unwrap();
            let script = std::str::from_utf8(&body).unwrap();

            assert!(script.contains(&format!("set base-url {expected_static_url}/public/blobs/")));
            assert_eq!(
                script.contains("set base-url ${nico-service-url}"),
                use_discovery
            );
            assert!(script.contains(
                "isset ${nico-discovered-pxe-url} && set nico-service-url ${nico-discovered-pxe-url} ||"
            ));
        }
    }

    #[tokio::test]
    async fn whoami_renders_an_interface_without_a_domain() {
        let state = test_app_state_with_templates();
        let metrics = MetricsCapture::for_registry(&state.otel_metrics.registry);
        let response = whoami(
            Machine {
                instructions: rpc::forge::CloudInitInstructions {
                    discovery_instructions: Some(rpc::forge::CloudInitDiscoveryInstructions {
                        machine_interface: Some(rpc::forge::MachineInterface {
                            hostname: "secondary-host".to_string(),
                            mac_address: "02:00:00:00:00:02".to_string(),
                            ..Default::default()
                        }),
                        ..Default::default()
                    }),
                    ..Default::default()
                },
            },
            State(state.clone()),
        )
        .await
        .into_response();

        assert_eq!(response.status(), axum::http::StatusCode::OK);
        let body = axum::body::to_bytes(response.into_body(), usize::MAX)
            .await
            .unwrap();
        let text = String::from_utf8(body.to_vec()).unwrap();
        assert!(text.contains("FQDN.....${boldoff}${white} secondary-host"));
        assert!(text.contains("MAC Address..${boldoff}${white} 02:00:00:00:00:02"));
        assert!(!text.contains("exit 106"));
        assert_eq!(
            metrics.counter_delta(
                "carbide_pxe_boot_outcomes_total",
                &[("endpoint", "whoami"), ("reason", "ok")],
            ),
            1.0,
        );
    }

    /// A whoami request with no discovery instructions serves the error
    /// template and moves the outcome counter -- previously this failure
    /// left no trace anywhere.
    #[tokio::test]
    async fn whoami_without_instructions_counts_instructions_empty() {
        let state = test_app_state();
        let metrics = MetricsCapture::for_registry(&state.otel_metrics.registry);

        let _ = whoami(
            Machine {
                instructions: Default::default(),
            },
            State(state.clone()),
        )
        .await;

        assert_eq!(
            metrics.counter_delta(
                "carbide_pxe_boot_outcomes_total",
                &[("endpoint", "whoami"), ("reason", "instructions_empty")],
            ),
            1.0,
        );
    }

    /// A boot request with an invalid `buildarch` never reaches the handler:
    /// the extractor rejects it with a 4xx and counts the outcome there.
    #[tokio::test]
    async fn invalid_buildarch_is_rejected_and_counted_at_the_extractor() {
        use axum::extract::FromRequestParts;

        let state = test_app_state();
        let metrics = MetricsCapture::for_registry(&state.otel_metrics.registry);

        let request = axum::http::Request::builder()
            .uri("/boot?buildarch=not-an-architecture")
            .body(())
            .expect("request");
        let (mut parts, _) = request.into_parts();
        let rejection = MachineInterface::from_request_parts(&mut parts, &state).await;

        assert!(
            rejection.is_err(),
            "a bad buildarch never reaches the handler"
        );
        assert_eq!(
            metrics.counter_delta(
                "carbide_pxe_boot_outcomes_total",
                &[("endpoint", "boot"), ("reason", "architecture_not_found")],
            ),
            1.0,
        );
    }
}
