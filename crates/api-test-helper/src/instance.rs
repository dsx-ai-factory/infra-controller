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

use std::future::Future;
use std::net::SocketAddr;
use std::time::Duration;

use carbide_uuid::machine::{MachineId, StableHostMachineId};
use eyre::{ContextCompat, WrapErr};
use rpc::forge::instance_interface_config::NetworkDetails;
use rpc::forge::instance_operating_system_config::Variant as OperatingSystemVariant;
use rpc::forge::{
    InlineIpxe, Instance, InstanceAllocationRequest, InstanceConfig, InstanceInterfaceConfig,
    InstanceInterfaceIpv6Config, InstanceList, InstanceNetworkAutoConfig, InstanceNetworkConfig,
    InstanceOperatingSystemConfig, InstancePhoneHomeLastContactRequest, InstanceReleaseRequest,
    InstancesByIdsRequest, InterfaceFunctionType, Metadata, TenantConfig, TenantState,
};

use super::machine::{get_by_id as get_machine_by_id, wait_for_state};
use crate::api_client;

const POWERED_OFF_ALERT_CLEAR_RETRIES: usize = 60;
const HEALTH_POLL_INTERVAL: Duration = Duration::from_millis(500);
// Exact wire message for Core's CarbideError::UnhealthyHost. Other
// FailedPrecondition responses do not establish that allocation was rejected.
const HEALTH_ADMISSION_REJECTION_MESSAGE: &str =
    "host is not available for allocation due to health probe alert";
// Bounds admission of retries after the first rejection. The initial precheck
// and every admitted RPC keep their own budgets, including the 60s RPC timeout.
const ALLOCATION_HEALTH_RETRY_WINDOW: Duration = Duration::from_secs(30);

async fn wait_for_powered_off_alert_to_clear(
    addrs: &[SocketAddr],
    host_machine_id: &StableHostMachineId,
) -> eyre::Result<()> {
    let machine_id = MachineId::from(host_machine_id);

    for _ in 0..POWERED_OFF_ALERT_CLEAR_RETRIES {
        let machine = get_machine_by_id(addrs, &machine_id).await?;

        let powered_off = machine
            .status
            .as_ref()
            .and_then(|status| status.health.as_ref())
            .is_some_and(|health| health.alerts.iter().any(|alert| alert.id == "PoweredOff"));

        if !powered_off {
            return Ok(());
        }

        tokio::time::sleep(HEALTH_POLL_INTERVAL).await;
    }

    eyre::bail!("machine {host_machine_id} still has a PoweredOff health alert");
}

async fn allocate_instance(
    addrs: &[SocketAddr],
    host_machine_id: &StableHostMachineId,
    request: InstanceAllocationRequest,
) -> eyre::Result<Instance> {
    allocate_with_health_convergence(
        request,
        wait_for_powered_off_alert_to_clear(addrs, host_machine_id),
        |request| async move {
            api_client::call(addrs, "AllocateInstance", |mut client| async move {
                client.allocate_instance(request).await
            })
            .await
        },
    )
    .await
}

async fn allocate_with_health_convergence<F, Fut>(
    request: InstanceAllocationRequest,
    power_health_precheck: impl Future<Output = eyre::Result<()>>,
    mut allocate: F,
) -> eyre::Result<Instance>
where
    F: FnMut(InstanceAllocationRequest) -> Fut,
    Fut: Future<Output = eyre::Result<Instance>>,
{
    power_health_precheck.await?;
    let mut retry_deadline = None;
    loop {
        let error = match allocate(request.clone()).await {
            Ok(instance) => return Ok(instance),
            Err(error)
                if error.downcast_ref::<tonic::Status>().is_some_and(|status| {
                    status.code() == tonic::Code::FailedPrecondition
                        && status.message() == HEALTH_ADMISSION_REJECTION_MESSAGE
                }) =>
            {
                error
            }
            Err(error) => return Err(error),
        };
        // Core's is_usable_as_instance check returns CarbideError::UnhealthyHost
        // before allocation writes. Retry that definitive rejection for any
        // blocking health alert, including a late Site Explorer PoweredOff report.
        // Other failures may have committed and must not be replayed.
        let deadline = *retry_deadline
            .get_or_insert_with(|| tokio::time::Instant::now() + ALLOCATION_HEALTH_RETRY_WINDOW);
        tracing::info!(
            host_machine_id = ?request.machine_id,
            error = %error,
            "Instance allocation rejected by health admission",
        );
        tokio::time::sleep_until(
            (tokio::time::Instant::now() + HEALTH_POLL_INTERVAL).min(deadline),
        )
        .await;
        if tokio::time::Instant::now() >= deadline {
            return Err(error.wrap_err(format!(
                "instance allocation for {:?} still rejected by health admission after {ALLOCATION_HEALTH_RETRY_WINDOW:?} retry window",
                request.machine_id,
            )));
        }
    }
}

/// Creates an instance on the requested network segment.
///
/// Waits for the host's `PoweredOff` alert to clear, then retries only Core's
/// definitive health-admission rejection with 500ms backoff for 30s after the first
/// rejection. Each RPC retains its 60s timeout and may finish after the retry
/// window. Other failures return immediately without replay. With
/// `wait_until_ready`, also waits for the host and instance to become ready.
pub async fn create(
    addrs: &[SocketAddr],
    host_machine_id: &StableHostMachineId,
    segment_id: &str,
    hostname: Option<&str>,
    phone_home_enable: bool,
    wait_until_ready: bool,
    keyset_ids: &[&str],
) -> eyre::Result<String> {
    tracing::info!(
        host_machine_id = %host_machine_id,
        network_segment_id = segment_id,
        "Creating instance",
    );

    let network = InstanceNetworkConfig {
        interfaces: vec![InstanceInterfaceConfig {
            function_type: InterfaceFunctionType::Physical as i32,
            network_segment_id: Some(segment_id.parse()?),
            ..Default::default()
        }],
        ..Default::default()
    };

    create_with_network(
        addrs,
        host_machine_id,
        network,
        hostname,
        phone_home_enable,
        wait_until_ready,
        keyset_ids,
    )
    .await
}

/// Creates an instance whose HostInband interfaces are resolved automatically
/// within the requested Flat VPC. Uses the precheck and health-admission retry
/// policy documented on [`create`].
pub async fn create_with_auto_host_inband_networking(
    addrs: &[SocketAddr],
    host_machine_id: &StableHostMachineId,
    flat_vpc_id: &str,
) -> eyre::Result<String> {
    tracing::info!(
        host_machine_id = %host_machine_id,
        flat_vpc_id,
        "Creating automatically-networked instance",
    );

    let network = InstanceNetworkConfig {
        interfaces: Vec::new(),
        auto_config: Some(InstanceNetworkAutoConfig {
            vpc_id: Some(flat_vpc_id.parse()?),
        }),
        ..Default::default()
    };

    create_with_network(addrs, host_machine_id, network, None, false, false, &[]).await
}

async fn create_with_network(
    addrs: &[SocketAddr],
    host_machine_id: &StableHostMachineId,
    network: InstanceNetworkConfig,
    hostname: Option<&str>,
    phone_home_enable: bool,
    wait_until_ready: bool,
    keyset_ids: &[&str],
) -> eyre::Result<String> {
    let request = InstanceAllocationRequest {
        machine_id: Some(*host_machine_id),
        config: Some(InstanceConfig {
            tenant: Some(TenantConfig {
                tenant_organization_id: "tenant_organization".to_string(),
                hostname: hostname.map(str::to_string),
                tenant_keyset_ids: keyset_ids.iter().map(ToString::to_string).collect(),
            }),
            os: Some(inline_ipxe_config(phone_home_enable)),
            network: Some(network),
            ..Default::default()
        }),
        metadata: Some(Metadata {
            name: "test_instance".to_string(),
            description: "tests/integration/instance".to_string(),
            ..Default::default()
        }),
        ..Default::default()
    };
    let instance = allocate_instance(addrs, host_machine_id, request).await?;
    let instance_id = instance
        .id
        .context("AllocateInstance response has no instance ID")?
        .to_string();
    tracing::info!(
        instance_id = %instance_id,
        "Instance created",
    );

    if !wait_until_ready {
        return Ok(instance_id);
    }

    wait_for_state(addrs, host_machine_id, "Assigned/Ready").await?;

    if phone_home_enable {
        wait_for_instance_state(addrs, &instance_id, "PROVISIONING").await?;
        let before_phone = get_instance_state(addrs, &instance_id).await?;
        assert_eq!(before_phone, "PROVISIONING");
        // Phone home to transition to the ready state
        phone_home(addrs, &instance_id, host_machine_id).await?;
        wait_for_instance_state(addrs, &instance_id, "READY").await?;
        let after_phone = get_instance_state(addrs, &instance_id).await?;
        assert_eq!(after_phone, "READY");
    }

    // These 2 states should be equivalent
    wait_for_instance_state(addrs, &instance_id, "READY").await?;
    wait_for_state(addrs, host_machine_id, "Assigned/Ready").await?;

    tracing::info!(
        instance_id = %instance_id,
        "Instance is ready",
    );

    Ok(instance_id)
}

/// Allocates an instance with dual-stack VPC prefixes.
/// Takes a primary (v4) VPC prefix ID and an optional v6 VPC prefix ID.
/// Uses the precheck and health-admission retry policy documented on [`create`].
pub async fn create_with_vpc_prefixes(
    addrs: &[SocketAddr],
    host_machine_id: &StableHostMachineId,
    tenant_organization_id: &str,
    vpc_prefix_ids: &[&str],
) -> eyre::Result<String> {
    tracing::info!(
        %host_machine_id,
        ?vpc_prefix_ids,
        "Creating instance",
    );

    let v4_id = vpc_prefix_ids
        .first()
        .ok_or_else(|| eyre::eyre!("at least one VPC prefix ID required"))?;

    let ipv6_interface_config = vpc_prefix_ids
        .get(1)
        .map(|v6_id| v6_id.parse::<carbide_uuid::vpc::VpcPrefixId>())
        .transpose()
        .wrap_err("invalid IPv6 VPC prefix ID")?
        .map(|vpc_prefix_id| InstanceInterfaceIpv6Config {
            vpc_prefix_id: Some(vpc_prefix_id),
            ip_address: None,
        });
    let interface = InstanceInterfaceConfig {
        function_type: InterfaceFunctionType::Physical as i32,
        network_details: Some(NetworkDetails::VpcPrefixId(v4_id.parse()?)),
        ipv6_interface_config,
        ..Default::default()
    };

    let request = InstanceAllocationRequest {
        machine_id: Some(*host_machine_id),
        config: Some(InstanceConfig {
            tenant: Some(TenantConfig {
                tenant_organization_id: tenant_organization_id.to_string(),
                ..Default::default()
            }),
            network: Some(InstanceNetworkConfig {
                interfaces: vec![interface],
                ..Default::default()
            }),
            os: Some(inline_ipxe_config(false)),
            ..Default::default()
        }),
        metadata: Some(Metadata {
            name: "test_instance_dual_stack".to_string(),
            description: "tests/integration/dual_stack_instance".to_string(),
            ..Default::default()
        }),
        ..Default::default()
    };
    let instance = allocate_instance(addrs, host_machine_id, request).await?;
    let instance_id = instance
        .id
        .context("AllocateInstance response has no instance ID")?
        .to_string();
    tracing::info!(
        instance_id = %instance_id,
        ?vpc_prefix_ids,
        "Instance created",
    );
    Ok(instance_id)
}

pub async fn release(
    addrs: &[SocketAddr],
    host_machine_id: &MachineId,
    instance_id: &str,
    wait_until_ready: bool,
) -> eyre::Result<()> {
    tracing::info!(
        instance_id,
        host_machine_id = %host_machine_id,
        "Releasing instance",
    );

    let request = InstanceReleaseRequest {
        id: Some(instance_id.parse()?),
        ..Default::default()
    };
    api_client::call(addrs, "ReleaseInstance", |mut client| async move {
        client.release_instance(request).await
    })
    .await?;
    tracing::info!("ReleaseInstance response received");

    if !wait_until_ready {
        return Ok(());
    }

    wait_for_instance_state(addrs, instance_id, "TERMINATING").await?;
    wait_for_state(addrs, host_machine_id, "Assigned/BootingWithDiscoveryImage").await?;

    let instances = find_instances_by_ids(addrs, instance_id).await?;
    let ip_address = instances
        .instances
        .first()
        .and_then(|instance| instance.status.as_ref())
        .and_then(|status| status.network.as_ref())
        .and_then(|network| {
            network
                .interfaces
                .iter()
                .find_map(|interface| interface.addresses.first())
        });
    if let Some(ip_address) = ip_address {
        tracing::info!(instance_id, ip_address, "Instance is terminating",);
    } else {
        tracing::info!(instance_id, "Instance is terminating",);
    }

    wait_for_state(addrs, host_machine_id, "WaitingForCleanup/HostCleanup").await?;
    let instances = find_instances_by_ids(addrs, instance_id).await?;
    tracing::info!(
        instance_count = instances.instances.len(),
        "FindInstancesByIds response received",
    );
    eyre::ensure!(
        instances.instances.is_empty(),
        "FindInstancesByIds returned released instance {instance_id}"
    );

    tracing::info!(instance_id, "Instance is released",);

    Ok(())
}

pub async fn phone_home(
    addrs: &[SocketAddr],
    instance_id: &str,
    host_machine_id: &MachineId,
) -> eyre::Result<()> {
    tracing::info!(
        %host_machine_id,
        instance_id,
        "Phoning home",
    );

    let request = InstancePhoneHomeLastContactRequest {
        instance_id: Some(instance_id.parse()?),
    };
    api_client::call(
        addrs,
        "UpdateInstancePhoneHomeLastContact",
        |mut client| async move {
            client
                .update_instance_phone_home_last_contact(request)
                .await
        },
    )
    .await?;

    Ok(())
}

pub async fn get_instance_state(addrs: &[SocketAddr], instance_id: &str) -> eyre::Result<String> {
    let instance = get_by_id(addrs, instance_id).await?;
    let state = instance
        .status
        .context("instance has no status")?
        .tenant
        .context("instance has no tenant status")?
        .state;
    let state = TenantState::try_from(state)
        .wrap_err("instance has an unknown tenant state")?
        .as_str_name()
        .to_string();
    tracing::info!(
        instance_state = %state,
        "Current instance state",
    );

    Ok(state)
}

pub async fn get_by_machine_id(
    addrs: &[SocketAddr],
    machine_id: &str,
) -> eyre::Result<InstanceList> {
    let machine_id: MachineId = machine_id.parse()?;
    api_client::call(addrs, "FindInstanceByMachineID", |mut client| async move {
        client.find_instance_by_machine_id(machine_id).await
    })
    .await
}

pub async fn get_by_id(addrs: &[SocketAddr], instance_id: &str) -> eyre::Result<Box<Instance>> {
    find_instances_by_ids(addrs, instance_id)
        .await?
        .instances
        .into_iter()
        .next()
        .map(Box::new)
        .ok_or_else(|| eyre::eyre!("instance {instance_id} was not returned by FindInstancesByIds"))
}

async fn find_instances_by_ids(
    addrs: &[SocketAddr],
    instance_id: &str,
) -> eyre::Result<InstanceList> {
    let request = InstancesByIdsRequest {
        instance_ids: vec![instance_id.parse()?],
    };
    api_client::call(addrs, "FindInstancesByIds", |mut client| async move {
        client.find_instances_by_ids(request).await
    })
    .await
}

fn inline_ipxe_config(phone_home_enabled: bool) -> InstanceOperatingSystemConfig {
    InstanceOperatingSystemConfig {
        variant: Some(OperatingSystemVariant::Ipxe(InlineIpxe {
            ipxe_script: "chain --autofree https://boot.netboot.xyz".to_string(),
        })),
        phone_home_enabled,
        user_data: Some("hello".to_string()),
        ..Default::default()
    }
}

/// Waits for an instance to reach a certain state
pub async fn wait_for_instance_state(
    addrs: &[SocketAddr],
    instance_id: &str,
    target_state: &str,
) -> eyre::Result<()> {
    const MAX_WAIT: std::time::Duration = std::time::Duration::from_secs(30);
    let start = std::time::Instant::now();

    let mut latest_state = String::new();

    tracing::info!(instance_id, target_state, "Waiting for Instance state",);
    while start.elapsed() < MAX_WAIT {
        latest_state = get_instance_state(addrs, instance_id).await?;

        if latest_state.contains(target_state) {
            return Ok(());
        }
        tracing::info!(
            instance_state = %latest_state,
            "Current instance state",
        );
        tokio::time::sleep(std::time::Duration::from_secs(1)).await;
    }

    eyre::bail!(
        "even after {MAX_WAIT:?} time, {instance_id} did not reach state {target_state}\n
        latest state: {latest_state}"
    );
}

#[cfg(test)]
mod tests {
    use std::cell::Cell;
    use std::collections::VecDeque;
    use std::future::ready;

    use super::*;

    const HEALTH_REJECTION: &str = "host is not available for allocation due to health probe alert";

    fn rejected_by_health() -> eyre::Result<Instance> {
        Err::<Instance, _>(tonic::Status::failed_precondition(HEALTH_REJECTION))
            .wrap_err_with(|| "calling AllocateInstance")
    }

    #[tokio::test(start_paused = true)]
    async fn allocation_preserves_precheck_request_and_inflight_budgets() {
        let prechecked = Cell::new(false);
        let mut requests = Vec::new();
        let expected = Instance {
            id: Some(
                "180d757d-0693-484a-ab28-647621916a56"
                    .parse()
                    .expect("instance ID"),
            ),
            ..Default::default()
        };
        let request = InstanceAllocationRequest {
            machine_id: Some(
                "fm100htjtiaehv1n5vh67tbmqq4eabcjdng40f7jupsadbedhruh6rag1l0"
                    .parse()
                    .expect("host machine ID"),
            ),
            config: Some(InstanceConfig {
                tenant: Some(TenantConfig {
                    tenant_organization_id: "tenant_organization".to_string(),
                    ..Default::default()
                }),
                ..Default::default()
            }),
            ..Default::default()
        };
        assert!(!request.allow_unhealthy_machine);
        let started = tokio::time::Instant::now();
        let instance = allocate_with_health_convergence(
            request.clone(),
            async {
                tokio::time::sleep(Duration::from_secs(31)).await;
                prechecked.set(true);
                Ok(())
            },
            |request| {
                assert!(prechecked.get(), "precheck must finish before allocation");
                requests.push(request);
                let result = match requests.len() {
                    1 => rejected_by_health(),
                    2 => Ok(expected.clone()),
                    _ => panic!("successful allocation must not be replayed"),
                };
                async move {
                    // Both the first and retried RPC may exceed the retry window.
                    tokio::time::sleep(Duration::from_secs(59)).await;
                    result
                }
            },
        )
        .await
        .expect("allocation recovers from the definitive rejection");

        assert_eq!(instance, expected);
        assert_eq!(requests, vec![request.clone(), request]);
        assert_eq!(started.elapsed(), Duration::from_millis(149_500));
    }

    #[tokio::test(start_paused = true)]
    async fn allocation_preserves_precheck_failure_without_sending_request() {
        let error = allocate_with_health_convergence(
            InstanceAllocationRequest::default(),
            async {
                tokio::time::sleep(Duration::from_secs(31)).await;
                Err(
                    std::io::Error::other("machine host still has a PoweredOff health alert")
                        .into(),
                )
            },
            |_| -> std::future::Ready<eyre::Result<Instance>> {
                panic!("failed precheck must prevent allocation")
            },
        )
        .await
        .expect_err("precheck failure");

        assert_eq!(
            error
                .downcast_ref::<std::io::Error>()
                .expect("original precheck error")
                .to_string(),
            "machine host still has a PoweredOff health alert",
        );
    }

    #[tokio::test(start_paused = true)]
    async fn allocation_preserves_terminal_errors_without_replay() {
        struct Case {
            name: &'static str,
            health_rejected_first: bool,
            delay: Duration,
            error: eyre::Report,
        }
        let cases = [
            Case {
                name: "different admission message containing health text",
                health_rejected_first: false,
                delay: Duration::ZERO,
                error: tonic::Status::failed_precondition(format!(
                    "{HEALTH_REJECTION}: outcome unknown"
                ))
                .into(),
            },
            Case {
                name: "same message with ambiguous status",
                health_rejected_first: false,
                delay: Duration::ZERO,
                error: tonic::Status::unavailable(HEALTH_REJECTION).into(),
            },
            Case {
                name: "ambiguous RPC failure after safe rejection",
                health_rejected_first: true,
                delay: Duration::from_secs(59),
                error: tonic::Status::unavailable("allocation reply lost").into(),
            },
            Case {
                name: "ambiguous timeout after safe rejection",
                health_rejected_first: true,
                delay: Duration::from_secs(60),
                error: eyre::eyre!("AllocateInstance timed out after 60s"),
            },
        ];
        for case in cases {
            let expected = format!("{:#}", case.error);
            let expected_code = case
                .error
                .downcast_ref::<tonic::Status>()
                .map(tonic::Status::code);
            let mut results = VecDeque::new();
            if case.health_rejected_first {
                results.push_back((Duration::ZERO, rejected_by_health()));
            }
            results.push_back((case.delay, Err(case.error)));
            let started = tokio::time::Instant::now();
            let returned = allocate_with_health_convergence(
                InstanceAllocationRequest::default(),
                ready(Ok(())),
                |_| {
                    let (delay, result) = results
                        .pop_front()
                        .expect("terminal error must not be replayed");
                    async move {
                        tokio::time::sleep(delay).await;
                        result
                    }
                },
            )
            .await
            .expect_err(case.name);

            assert_eq!(format!("{returned:#}"), expected, "{}", case.name);
            assert_eq!(
                returned
                    .downcast_ref::<tonic::Status>()
                    .map(tonic::Status::code),
                expected_code,
                "{}",
                case.name,
            );
            let backoff = if case.health_rejected_first {
                HEALTH_POLL_INTERVAL
            } else {
                Duration::ZERO
            };
            assert_eq!(started.elapsed(), case.delay + backoff, "{}", case.name);
            assert!(results.is_empty(), "{}", case.name);
        }
    }

    #[tokio::test(start_paused = true)]
    async fn allocation_stops_before_retry_deadline_without_starting_another_rpc() {
        let mut attempts = 0;
        let started = tokio::time::Instant::now();
        let error = tokio::time::timeout(
            ALLOCATION_HEALTH_RETRY_WINDOW + Duration::from_secs(1),
            allocate_with_health_convergence(
                InstanceAllocationRequest::default(),
                ready(Ok(())),
                |_| {
                    attempts += 1;
                    assert!(attempts <= 60, "retry loop must make bounded progress");
                    ready(rejected_by_health())
                },
            ),
        )
        .await
        .expect("retry loop must finish before the watchdog")
        .expect_err("persistent health rejection");

        assert_eq!(started.elapsed(), ALLOCATION_HEALTH_RETRY_WINDOW);
        assert_eq!(attempts, 60, "no attempt may start at the deadline");
        assert!(
            error
                .to_string()
                .contains(&format!("{ALLOCATION_HEALTH_RETRY_WINDOW:?} retry window"))
        );
        let status = error
            .downcast_ref::<tonic::Status>()
            .expect("final health rejection");
        assert_eq!(status.code(), tonic::Code::FailedPrecondition);
        assert_eq!(status.message(), HEALTH_REJECTION);
    }
}
