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
use std::fs::File;
use std::io::Read;
use std::sync::Arc;
use std::time::Duration;

use carbide_host_support::dpa_cmds::{DpaCommand, OpCode};
use carbide_host_support::registration;
use carbide_host_support::run_control::RunControl;
use carbide_instrument::Instrumentation;
use carbide_uuid::machine::MachineId;
use chrono::{DateTime, Days, TimeDelta, Utc};
use clap::CommandFactory;
use libmlx::device::cmd::device::args::DeviceArgs;
use libmlx::device::cmd::device::cmds::handle as handle_mlx_device;
use libmlx::device::discovery::{DeviceDiscoveryError, discover_device_with_settlement};
use libmlx::firmware::operation::{SupervisorConfig, SupervisorLaunchError};
use libmlx::lockdown::cmd::cmds::handle_lockdown as handle_mlx_lockdown;
use rpc::carbide_tls_client::CarbideClientConfig;
use rpc::forge::ForgeAgentControlResponse;
use rpc::forge_agent_control_response::Action;
use rpc::protos::mlx_device::{
    LockStatus, MlxObservation, MlxObservationReport, PublishMlxObservationReportRequest,
    PublishMlxObservationReportResponse,
};
use rpc::{
    ForgeScoutErrorReport, forge as rpc_forge, forge_agent_control_response as fac,
    scout_firmware_upgrade as sfu,
};
use tokio::task::JoinSet;
use x509_parser::pem::parse_x509_pem;
use x509_parser::prelude::{FromDer, X509Certificate};

use crate::cfg::{AutoDetect, Command, MlxAction, Mode, Options};
use crate::deprovision::NicOptionRom;
use crate::platform::{LinuxScout, ScoutPlatform};
use crate::{
    CarbideClientError, CarbideClientResult, IN_QEMU_VM, MAX_FIRMWARE_UPGRADE_STATUS_FIELD_SIZE,
    client, discovery, firmware_upgrade, lldp_report, machine_validation, metrics, mlx_access,
    mlx_device, mlx_lockdown, register, stream,
};

#[cfg(test)]
#[path = "firmware_upgrade_action_tests.rs"]
mod firmware_upgrade_action_tests;

pub(super) const POLL_INTERVAL: Duration = Duration::from_secs(60);
// A blocked filesystem lookup can outlive the Core offer that started it.
static SCRIPT_RECEIPT_LOOKUP: tokio::sync::Semaphore = tokio::sync::Semaphore::const_new(1);
#[derive(Clone, Copy)]
pub struct ScoutTimings {
    pub poll_interval: Duration,
    pub stream_reconnect_interval: Duration,
    /// When supplied, retry startup after the normal registration attempt fails.
    pub startup_retry_interval: Option<Duration>,
    pub action_retry_interval: Duration,
}

impl Default for ScoutTimings {
    fn default() -> Self {
        Self {
            poll_interval: POLL_INTERVAL,
            stream_reconnect_interval: Duration::from_secs(10),
            startup_retry_interval: None,
            action_retry_interval: Duration::from_secs(30),
        }
    }
}

const LLDP_COLLECTION_INTERVAL: Duration = Duration::from_secs(60);
const CLOUD_INIT_OUTPUT_LOG: &str = "/var/log/cloud-init-output.log";

/// Listed explicitly so that a value we do not recognize is treated as unknown
/// rather than as a failure; cloud-init offers no stability guarantee here.
const CLOUD_INIT_STATUS_NOT_CLEAN: &[&str] =
    &["not run", "not started", "running", "error", "disabled"];

/// Backstop against `--wait` never returning, which would strand the machine in
/// discovery. The real bound on customization is cloud-init's own unit timeout,
/// so this is set well above any legitimate run rather than tuned to one.
const CLOUD_INIT_WAIT_TIMEOUT: Duration = Duration::from_secs(600);

async fn check_if_running_in_qemu() {
    use tokio::process::Command;
    let output = match Command::new("systemd-detect-virt").output().await {
        Ok(s) => s,
        Err(_) => {
            // Not sure. But if above command is not present,
            // assume it real machine.
            return;
        }
    };

    if let Ok(x) = String::from_utf8(output.stdout)
        && x.trim() != "none"
    {
        IN_QEMU_VM.write().await.in_qemu = true;
    }
}

/// Runs the Linux Scout command selected by the process arguments.
pub async fn run_cli() -> Result<(), eyre::Report> {
    let config = Options::load();
    if config.version {
        println!("{}", carbide_version::version!());
        return Ok(());
    }

    // Purely local interrogation for troubleshooting.
    if matches!(config.subcmd, Some(Command::LldpNeighbors)) {
        let neighbors = carbide_host_support::lldp_collector::collect_lldp_neighbors().await?;
        println!("{neighbors:#?}");
        return Ok(());
    }

    check_if_running_in_qemu().await;

    carbide_host_support::init_logging("nico-scout")?;

    tracing::info!(
        mode = %config.mode,
        version_requested = config.version,
        "Running scout",
    );

    match config.mode {
        Mode::Service => run_as_service(&config).await?,
        Mode::Standalone => run_standalone(&config).await?,
    }
    Ok(())
}

async fn initial_setup(
    config: &Options,
    platform: &dyn ScoutPlatform,
) -> Result<(uuid::Uuid, MachineId), eyre::Report> {
    // we use the same retry params for both: retrying the discover_machine
    // call, as well as retrying the whole attestation sequence: discover_machine + attest_quote
    let retry = registration::DiscoveryRetry {
        secs: config.discovery_retry_secs,
        max: config.discovery_retries_max,
    };

    let (machine_id, interface_id) = match register::Registration::Initial
        .run(config, platform, config.machine_interface_id, &retry)
        .await
    {
        Ok(machine_id) => machine_id,
        Err(error) => return Err(report_registration_error(config, error).await),
    };

    if !platform.reboot_reported() {
        discovery::rebooted(config, &machine_id).await?;
        platform.mark_reboot_reported()?;
    }

    let machine_interface_id = if let Some(interface_id) = config.machine_interface_id {
        interface_id
    } else if let Some(interface_id) = interface_id {
        interface_id
    } else {
        return Err(eyre::eyre!(
            "machine_interface_id is unknown. can't continue"
        ));
    };

    Ok((machine_interface_id, machine_id))
}

/// Reports a registration failure, but returns the original error even if reporting fails.
async fn report_registration_error(config: &Options, error: CarbideClientError) -> eyre::Report {
    if let Err(report_error) =
        report_scout_error(config, None, config.machine_interface_id, &error).await
    {
        tracing::error!(error = %report_error, "Failed to report registration error");
    }

    error.into()
}

pub(super) async fn run_as_service(config: &Options) -> Result<(), eyre::Report> {
    // A local inspection request must never fall through to registration just
    // because the caller omitted `--mode standalone`.
    if matches!(&config.subcmd, Some(Command::Mlx(mlx)) if matches!(&mlx.action, MlxAction::Firmware(_)))
    {
        eyre::bail!("firmware preflight requires --mode standalone");
    }

    // Stand up the metrics/scrape endpoint when it is configured. The meter
    // provider must stay alive for the lifetime of the service: dropping it
    // shuts down the Prometheus exporter. The endpoint is opt-in -- without
    // --metrics-listen-addr scout installs no meter and the counters below are
    // no-ops.
    let (_metrics_guard, instrumentation) = match config.metrics_listen_addr {
        Some(address) => {
            let metrics_setup =
                metrics_endpoint::new_metrics_setup("nico-scout", "forge-system", true)?;
            carbide_instrument::log_events::register(&metrics_setup.meter);
            let metrics_config = metrics_endpoint::MetricsEndpointConfig {
                instrumentation: metrics_setup.instrumentation.clone(),
                address,
                registry: metrics_setup.registry,
                health_controller: Some(metrics_setup.health_controller),
                additional_prefix: None,
            };
            // The endpoint's /health and /ready report process liveness (the
            // default HealthController state), not scout readiness.
            tokio::spawn(async move {
                tracing::info!("Spawning metrics endpoint on {}", metrics_config.address);
                if let Err(e) = metrics_endpoint::run_metrics_endpoint(&metrics_config).await {
                    tracing::error!("Metrics endpoint error: {e}");
                }
            });
            (
                Some(metrics_setup.meter_provider),
                metrics_setup.instrumentation,
            )
        }
        #[expect(
            clippy::disallowed_methods,
            reason = "an embedding process can provide the meter when Scout has no metrics endpoint"
        )]
        None => (None, Instrumentation::global()),
    };

    let control = RunControl::default();
    let mut term = tokio::signal::unix::signal(tokio::signal::unix::SignalKind::terminate())?;
    let service = run_service(
        config,
        Arc::new(LinuxScout),
        instrumentation,
        control.clone(),
        ScoutTimings::default(),
        None,
    );
    tokio::pin!(service);
    tokio::select! {
        result = &mut service => result,
        _ = term.recv() => {
            control.cancellation().cancel();
            service.await
        }
    }
}

pub(super) async fn run_service(
    config: &Options,
    platform: Arc<dyn ScoutPlatform>,
    instrumentation: Instrumentation,
    control: RunControl,
    timings: ScoutTimings,
    stream_config: Option<CarbideClientConfig>,
) -> eyre::Result<()> {
    let control = control.child();
    let mut background_tasks = JoinSet::new();
    let result = service_loop(
        config,
        platform,
        instrumentation,
        &control,
        timings,
        stream_config,
        &mut background_tasks,
    )
    .await;
    control.cancellation().cancel();
    background_tasks.join_all().await;
    result
}

async fn service_loop(
    config: &Options,
    platform: Arc<dyn ScoutPlatform>,
    instrumentation: Instrumentation,
    control: &RunControl,
    timings: ScoutTimings,
    stream_config: Option<CarbideClientConfig>,
    background_tasks: &mut JoinSet<()>,
) -> eyre::Result<()> {
    // Blocks: scout must not describe a machine that is still being set up.
    // Ahead of registration so that a customization failure bad enough to break
    // registration is still reported; that is why ReportForgeScoutError permits
    // the Anonymous principal, since the client cert arrives in the
    // DiscoverMachine response.
    let (machine_interface_id, machine_id) = loop {
        let Some(active) = control.enter().await else {
            return Ok(());
        };
        let initialized = control
            .cancellation()
            .run_until_cancelled(async {
                report_cloud_init_outcome(config, platform.as_ref()).await;
                initial_setup(config, platform.as_ref()).await
            })
            .await;
        drop(active);
        match initialized {
            Some(Ok(identity)) => break identity,
            Some(Err(error)) => {
                let removed = error
                    .downcast_ref::<CarbideClientError>()
                    .and_then(crate::runtime::status_code)
                    == Some(tonic::Code::NotFound);
                let Some(delay) = timings.startup_retry_interval.filter(|_| !removed) else {
                    return Err(error);
                };
                tracing::debug!(%error, "Scout startup pending");
                control.sleep(delay).await;
            }
            None => return Ok(()),
        }
    };
    platform.registered(machine_id);

    // set up a task to check once a day if certs are less than two days from expiry
    let client_cert = config.client_cert.clone();

    let mut next_certs_check_time = get_next_certs_check_datetime()?;

    // Registration must finish before inventory is published. Keep the report
    // pending if an operation from an earlier Scout process still owns hardware.
    let mut device_report_pending = Some(mlx_device::PendingDeviceReport::Startup(machine_id));
    let publish_mlx = platform.mlx_unavailable().is_none();
    if publish_mlx {
        let Some(_active) = control.enter().await else {
            return Ok(());
        };
        mlx_device::publish_device_report_if_pending(
            config,
            &mut device_report_pending,
            &instrumentation,
        )
        .await;
    }

    // Report LLDP neighbors on each poll, re-sending only when the snapshot
    // changes. The reporter's cache must live across loop iterations.
    let mut lldp = if platform.reports_lldp() {
        let reporter = lldp_report::LldpReporter::new(
            machine_id,
            config.api.clone(),
            client::carbide_client_config(config),
        );
        let platform = platform.clone();
        let latest = carbide_host_support::lldp_collector_task::start_lldp_collector(
            move || {
                let platform = platform.clone();
                async move { platform.lldp_neighbors().await }
            },
            LLDP_COLLECTION_INTERVAL,
            background_tasks,
            control.cancellation().clone(),
        );
        Some((reporter, latest))
    } else {
        None
    };

    let mut discovery_action = discovery::DiscoveryAction::default();
    let mut scout_stream_started = false;
    let mut firmware_lookup = FirmwareScriptLookup {
        skip_receipts: !publish_mlx,
        ..Default::default()
    };
    loop {
        {
            let Some(_active) = control.enter().await else {
                return Ok(());
            };
            if config.core_client.is_none() && is_time_to_check_certs_expiry(next_certs_check_time)
            {
                next_certs_check_time = get_next_certs_check_datetime()?;
                tracing::info!(
                    %next_certs_check_time,
                    "Renewed next certificate check time",
                );

                if check_certs_validity(&client_cert)? {
                    initial_setup(config, platform.as_ref()).await?;
                }
            }
            if let Some((reporter, latest)) = &mut lldp
                && let Some(collected) = latest.latest()
            {
                lldp_report::report_lldp_neighbors(reporter, collected).await;
            }
        }

        let Some(result) = control
            .cancellation()
            .run_until_cancelled(firmware_lookup.poll(
                config,
                &machine_id,
                timings,
                Some(&mut discovery_action),
                control,
            ))
            .await
        else {
            return Ok(());
        };
        // A deferred firmware lookup already waited for the next poll.
        let firmware_deferred = matches!(result, Ok(None));
        {
            let Some(_active) = control.enter().await else {
                return Ok(());
            };
            let polled = match result {
                Ok(action) => action,
                Err(error) if config.core_client.is_some() => {
                    if crate::runtime::status_code(&error) == Some(tonic::Code::NotFound) {
                        return Err(error.into());
                    }
                    tracing::warn!(%machine_id, %error, "Scout control request failed");
                    None
                }
                Err(error) if discovery_action.awaiting_quote() => {
                    tracing::warn!(%error, "Control poll failed while waiting for a fresh quote");
                    if let Err(error) =
                        report_scout_error(config, None, Some(machine_interface_id), &error).await
                    {
                        tracing::warn!(%error, "Could not report the failed control poll");
                    }
                    None
                }
                Err(error) => {
                    report_scout_error(config, None, Some(machine_interface_id), &error).await?;
                    Some((ForgeAgentControlResponse::noop(), None))
                }
            };
            if let Some((response, script_poll)) = polled {
                if response.action.is_none() {
                    tracing::warn!("API response did not contain an action, skipping.");
                }
                if let Some(action) = discovery_action.action_to_handle(
                    response.action,
                    Duration::from_secs(config.discovery_retry_secs),
                ) {
                    let action_name = action.as_str_name();
                    // Capture the action label before handle_action consumes `action`.
                    let scout_action = metrics::ScoutAction::from(&action);
                    let result = handle_action(
                        action,
                        &machine_id,
                        machine_interface_id,
                        ActionContext {
                            config,
                            platform: platform.as_ref(),
                            instrumentation: &instrumentation,
                        },
                        script_poll,
                        Some(&mut discovery_action),
                        &mut device_report_pending,
                    )
                    .await;
                    if config.core_client.is_some()
                        && result.as_ref().err().and_then(crate::runtime::status_code)
                            == Some(tonic::Code::NotFound)
                    {
                        return result.map_err(Into::into);
                    }
                    instrumentation.emit(match result {
                        Ok(()) => metrics::ScoutActionHandled::Ok {
                            action: scout_action,
                            action_name,
                        },
                        Err(error) => metrics::ScoutActionHandled::Error {
                            action: scout_action,
                            action_name,
                            error: error.to_string(),
                        },
                    });
                }
            }

            if publish_mlx {
                // Retry a deferred scan, including inventory requested by a missing
                // firmware receipt. Receipt polling continues while hardware is busy.
                mlx_device::publish_device_report_if_pending(
                    config,
                    &mut device_report_pending,
                    &instrumentation,
                )
                .await;
            }

            // Keep the stream behind the first control exchange.
            if !scout_stream_started {
                scout_stream_started = true;
                background_tasks.spawn(stream::run(
                    machine_id,
                    config.clone(),
                    stream_config.clone(),
                    platform.mlx_unavailable(),
                    timings.stream_reconnect_interval,
                    instrumentation.clone(),
                    control.cancellation().clone(),
                ));
            }
        }
        if !firmware_deferred {
            control.sleep(timings.poll_interval).await;
        }
    }
}

pub(super) async fn run_standalone(config: &Options) -> Result<(), eyre::Report> {
    #[expect(
        clippy::disallowed_methods,
        reason = "standalone Scout can run with the embedding process's meter"
    )]
    let instrumentation = Instrumentation::global();
    // Implement the logic for standalone mode here
    let subcmd: &Command = match &config.subcmd {
        None => {
            Options::command().print_long_help()?;
            std::process::exit(1);
        }
        Some(s) => match s {
            // The mlx-device subcommand doesn't need to be run with any
            // sort of API integration; it's intended purely for interrogating
            // the state of Mellanox devices on the machine, to see what
            // Carbide will see re: reporting, troubleshooting, etc. Just
            // run the command locally and exit.
            Command::Mlx(mlx) => match &mlx.action {
                MlxAction::Device(mlx_device) => {
                    // The mlx device subcommand doesn't need to be run with any
                    // sort of API integration; it's intended purely for interrogating
                    // the state of Mellanox devices on the machine, to see what
                    // Carbide will see re: reporting, troubleshooting, etc. Just
                    // run the command locally and exit.
                    let device_args = DeviceArgs {
                        action: mlx_device.action.clone(),
                    };
                    handle_mlx_device(device_args).map_err(|e| eyre::eyre!("{e}"))?;
                    return Ok(());
                }
                MlxAction::Lockdown(mlx_lockdown) => {
                    handle_mlx_lockdown(mlx_lockdown.action.clone())
                        .map_err(|e| eyre::eyre!("{e}"))?;
                    return Ok(());
                }
                MlxAction::Firmware(mlx_firmware) => {
                    mlx_firmware.action.run(&instrumentation).await?;
                    return Ok(());
                }
            },
            _ => s,
        },
    };

    let (machine_interface_id, machine_id) = initial_setup(config, &LinuxScout).await?;

    //TODO Could be better; this for backward compatibility. Refactor required
    let mut firmware_lookup = FirmwareScriptLookup::default();
    let control = RunControl::default();
    let (controller_response, script_poll) = loop {
        match firmware_lookup
            .poll(config, &machine_id, ScoutTimings::default(), None, &control)
            .await
        {
            Ok(Some(action)) => break action,
            Ok(None) => continue,
            Err(error) => {
                report_scout_error(config, None, Some(machine_interface_id), &error).await?;
                break (ForgeAgentControlResponse::noop(), None);
            }
        }
    };
    let action = match subcmd {
        Command::AutoDetect(AutoDetect { .. }) => {
            let Some(action) = controller_response.action else {
                tracing::warn!("ForgeAgentControlResponse from server has no action: ignoring");
                return Ok(());
            };
            action
        }
        Command::Deprovision(_) => Action::reset(),
        Command::Discovery(_) => Action::discovery(),
        Command::Reset(_) => Action::reset(),
        Command::Logerror(_) => Action::log_error(),
        Command::MachineValidation(data) => {
            fac::Action::MachineValidation(fac::MachineValidation {
                is_enabled: true,
                context: data.context.clone(),
                validation_id: Some(data.validataion_id),
                filter: Some(fac::MachineValidationFilter {
                    tags: Vec::new(),
                    allowed_tests: Vec::new(),
                    run_unverfied_tests: None,
                    contexts: None,
                }),
            })
        }
        // This will have already been caught above and
        // handled, but we need to have it here to make
        // sure we match everything. Maybe this could
        // log something.
        Command::Mlx(_) => return Ok(()),
        // Handled in main() before logging/API setup; kept for exhaustiveness.
        Command::LldpNeighbors => return Ok(()),
    };

    handle_action(
        action,
        &machine_id,
        machine_interface_id,
        ActionContext {
            config,
            platform: &LinuxScout,
            instrumentation: &instrumentation,
        },
        script_poll,
        None,
        &mut None,
    )
    .await?;
    Ok(())
}

pub(super) type FirmwareScriptPoll =
    CarbideClientResult<(SupervisorConfig, firmware_upgrade::ScriptPoll)>;

pub(super) struct ActionContext<'a> {
    pub(super) config: &'a Options,
    pub(super) platform: &'a dyn ScoutPlatform,
    pub(super) instrumentation: &'a Instrumentation,
}

pub(super) async fn handle_action(
    action: Action,
    machine_id: &MachineId,
    machine_interface_id: uuid::Uuid,
    ActionContext {
        config,
        platform,
        instrumentation,
    }: ActionContext<'_>,
    script_poll: Option<FirmwareScriptPoll>,
    service_discovery: Option<&mut discovery::DiscoveryAction>,
    device_report_pending: &mut Option<mlx_device::PendingDeviceReport>,
) -> Result<(), CarbideClientError> {
    match action {
        fac::Action::Discovery(ref request) | fac::Action::Rediscovery(ref request) => {
            // Discovery prep must not scrub storage. NVMe/HDD cleanup is owned by RESET so
            // cleanup status is reported to the API and retried through the cleanup state.
            let registration = if service_discovery.is_some() {
                register::Registration::ServiceDiscovery
            } else {
                register::Registration::StandaloneDiscovery
            };
            let kind = if matches!(action, fac::Action::Discovery(_)) {
                discovery::DiscoveryKind::Initial
            } else {
                discovery::DiscoveryKind::AfterFirmwareUpdate
            };
            let retry = registration::DiscoveryRetry {
                secs: config.discovery_retry_secs,
                // Each resumed attempt also yields to polling on a transport failure.
                // Initial discovery keeps its configured transport retry budget.
                max: if service_discovery
                    .as_ref()
                    .is_some_and(|action| action.awaiting_quote())
                {
                    0
                } else {
                    config.discovery_retries_max
                },
            };
            let mut standalone = discovery::DiscoveryAction::default();
            service_discovery
                .unwrap_or(&mut standalone)
                .run(
                    platform.prepare_discovery(
                        &config.tpm_path,
                        kind,
                        NicOptionRom::requested(request.disable_host_nic_option_rom),
                    ),
                    registration.run(config, platform, Some(machine_interface_id), &retry),
                    discovery::completed(config, machine_id),
                )
                .await?;
        }
        fac::Action::Reset(request) => {
            tracing::info!("full deprovision starts.");
            if platform.is_host() {
                tracing::info!("Machine cleanup starting, we are running on a host.");
                let option_rom = NicOptionRom::requested(request.disable_host_nic_option_rom);
                let info = platform
                    .cleanup(machine_id, option_rom, instrumentation)
                    .await?;
                client::create_forge_client(config)
                    .await?
                    .cleanup_machine_completed(tonic::Request::new(info))
                    .await?;
            } else {
                tracing::info!("full deprovision skipped, we are not running on a host.");
            }
        }
        fac::Action::Rebuild(_) => {
            unimplemented!("Rebuild not written yet");
        }
        fac::Action::Noop(_) => {}
        fac::Action::LogError(_) => {
            logerror_to_carbide(config, platform, machine_interface_id, None)
                .await
                // Propagate the failure so `carbide_scout_actions_total` records this
                // as `outcome = error`, not a silent success.
                .map_err(|e| {
                    CarbideClientError::GenericError(format!("logerror_to_carbide failed: {e}"))
                })?
        }
        fac::Action::Retry(_) => {
            panic!(
                "Retrieved Retry action, which should be handled internally by query_api_with_retries"
            );
        }
        fac::Action::Measure(_) => {
            initial_setup(config, platform).await.map_err(|e| {
                CarbideClientError::GenericError(format!(
                    "Could not perform attestation at the request of forge agent control: {e}"
                ))
            })?;
        }
        fac::Action::MachineValidation(machine_validation) => {
            tracing::info!("Machine validation");
            let id = machine_validation.validation_id.ok_or_else(|| {
                CarbideClientError::GenericError(
                    "machine validation action missing validation_id".to_string(),
                )
            })?;
            let ret = if machine_validation.is_enabled {
                match platform
                    .validate(config, machine_id, id, machine_validation, instrumentation)
                    .await
                {
                    Ok(_) => {
                        tracing::info!("Machine validation completed");
                        Ok(())
                    }
                    Err(err) => Err(err),
                }
            } else {
                Ok(())
            };
            let machine_validation_error = ret.as_ref().err().map(|err| err.to_string());
            machine_validation::completed(config, machine_id, &id, machine_validation_error)
                .await?;
            return ret;
        }
        fac::Action::MlxAction(_)
        | fac::Action::MlxDeviceInfoReport(_)
        | fac::Action::FirmwareUpgrade(_)
            if platform.mlx_unavailable().is_some() =>
        {
            return Err(CarbideClientError::GenericError(
                "Mellanox hardware is unavailable on this platform".to_string(),
            ));
        }
        fac::Action::MlxAction(mlx_action) => {
            if let Some(refresh) =
                handle_mlxreport_action(config, machine_id, mlx_action, instrumentation).await
            {
                // A genuine startup report already covers the same physical inventory.
                device_report_pending.get_or_insert(refresh);
            }
            return Ok(());
        }
        fac::Action::MlxDeviceInfoReport(_) => {
            mlx_device::publish_requested_device_report(
                config,
                Some(*machine_id),
                device_report_pending,
            )
            .await?;
        }
        fac::Action::IdleMlxDeviceInfoReport(_) => {
            mlx_device::publish_requested_device_report(config, None, device_report_pending)
                .await?;
        }
        fac::Action::FirmwareUpgrade(firmware_upgrade) => {
            handle_firmware_upgrade_action(
                config,
                machine_id,
                firmware_upgrade.task,
                instrumentation,
                script_poll.ok_or_else(|| {
                    std::io::Error::other("firmware script action has no control poll")
                })?,
            )
            .await?;
        }
    }
    Ok(())
}

/// Capture the receipt before asking Core to confirm its current firmware task.
fn begin_firmware_script_poll() -> FirmwareScriptPoll {
    let supervisor_config = SupervisorConfig::from_env().map_err(|error| {
        let cause = match error {
            SupervisorLaunchError::Environment(_) => {
                "MLX_FIRMWARE_SUPERVISOR_LAUNCH must contain valid Unicode".to_string()
            }
            SupervisorLaunchError::Io { operation, source, .. } => format!("{operation}: {source}"),
            error => error.to_string(),
        };
        CarbideClientError::GenericError(format!(
            "{cause}; firmware script was not attempted; repair configuration while the task remains pending"
        ))
    })?;
    let poll = firmware_upgrade::ScriptPoll::begin(&supervisor_config)?;
    Ok((supervisor_config, poll))
}

/// A slow filesystem read is shared by successive control polls. The worker
/// never dispatches hardware and can outlive withdrawal of the offer.
#[derive(Default)]
struct FirmwareScriptLookup {
    skip_receipts: bool,
    pending: Option<tokio::sync::oneshot::Receiver<FirmwareScriptPoll>>,
}

impl FirmwareScriptLookup {
    async fn start(
        read: impl FnOnce() -> FirmwareScriptPoll + Send + 'static,
    ) -> std::io::Result<tokio::sync::oneshot::Receiver<FirmwareScriptPoll>> {
        let permit = SCRIPT_RECEIPT_LOOKUP
            .acquire()
            .await
            .expect("static semaphore is always open");
        let (send, receive) = tokio::sync::oneshot::channel();
        // Unlike a Tokio blocking task, an abandoned read must not hold up
        // runtime shutdown in standalone mode. The permit bounds live readers.
        std::thread::Builder::new()
            .name("firmware-receipt".into())
            .spawn(move || {
                let _permit = permit;
                send.send(read()).ok();
            })?;
        Ok(receive)
    }

    async fn receipt(&mut self) -> std::io::Result<FirmwareScriptPoll> {
        if self.pending.is_none() {
            self.pending = Some(Self::start(begin_firmware_script_poll).await?);
        }
        let result = self.pending.as_mut().expect("started receipt lookup").await;
        self.pending = None;
        result.map_err(std::io::Error::other)
    }

    /// None defers a firmware offer for this pass, leaving service maintenance
    /// and later Core actions independent of the filesystem read.
    async fn poll(
        &mut self,
        config: &Options,
        machine_id: &MachineId,
        timings: ScoutTimings,
        discovery_action: Option<&mut discovery::DiscoveryAction>,
        control: &RunControl,
    ) -> CarbideClientResult<Option<(ForgeAgentControlResponse, Option<FirmwareScriptPoll>)>> {
        let wait = timings.poll_interval;
        let next_poll = tokio::time::Instant::now() + wait;
        let offer = async {
            let reply = if discovery_action
                .as_ref()
                .is_some_and(|state| state.awaiting_quote())
            {
                let Some(_active) = control.enter().await else {
                    return Ok(None);
                };
                query_api(config, machine_id, 1, 1).await?
            } else {
                let Some(reply) =
                    query_api_with_retries(config, machine_id, timings, control).await?
                else {
                    return Ok(None);
                };
                reply
            };
            // A firmware offer withdraws Discovery even when its receipt is
            // deferred or Core changes its instruction during confirmation.
            if let Some(state) = discovery_action {
                state.observe_offer(reply.action.as_ref());
            }
            Ok::<_, CarbideClientError>(Some(reply))
        };
        let offer = if let Some(pending) = &mut self.pending {
            // A Core retry or a stalled response must not discard a slow read.
            // As soon as it finishes, ask Core afresh with the receipt in hand.
            tokio::select! {
                result = pending => {
                    self.pending = None;
                    let receipt = result.map_err(std::io::Error::other)?;
                    return Ok(Self::confirm(config, machine_id, receipt, next_poll, wait, control).await);
                }
                reply = offer => reply,
                _ = tokio::time::sleep_until(next_poll) => return Ok(None),
            }
        } else {
            offer.await
        };
        // Exhausted retries can leave the service waiting while it reports the
        // control error. Release a read that might finish during that wait.
        let Some(offer) = offer.inspect_err(|_| self.pending = None)? else {
            return Ok(None);
        };
        let use_core_action =
            config.mode == Mode::Service || matches!(config.subcmd, Some(Command::AutoDetect(_)));
        if self.skip_receipts
            || !use_core_action
            || !matches!(offer.action, Some(Action::FirmwareUpgrade(_)))
        {
            self.pending = None;
            return Ok(Some((offer, None)));
        }

        let Ok(receipt) = tokio::time::timeout(wait, self.receipt()).await else {
            return Ok(None);
        };
        Ok(Self::confirm(config, machine_id, receipt?, next_poll, wait, control).await)
    }

    /// Only a reply following this locked snapshot can authorize a script. If Core
    /// cannot confirm it, leave the next service pass or AutoDetect poll to ask afresh.
    async fn confirm(
        config: &Options,
        machine_id: &MachineId,
        receipt: FirmwareScriptPoll,
        next_poll: tokio::time::Instant,
        wait: Duration,
        control: &RunControl,
    ) -> Option<(ForgeAgentControlResponse, Option<FirmwareScriptPoll>)> {
        // Core's transport deadline ends when the headers arrive. Bound the
        // whole unary response while this Scout holds the directory lock.
        let confirmation = tokio::time::timeout(wait, async {
            let _active = control.enter().await?;
            Some(query_api(config, machine_id, 0, 1).await)
        });
        match confirmation.await {
            Ok(Some(Ok(action))) if !matches!(action.action, Some(Action::Retry(_))) => {
                let firmware = matches!(action.action, Some(Action::FirmwareUpgrade(_)));
                return Some((action, firmware.then_some(receipt)));
            }
            Ok(None) => return None,
            Ok(Some(Ok(_))) => {
                tracing::debug!(%machine_id, "Core requested a fresh firmware control poll")
            }
            Ok(Some(Err(error))) => {
                tracing::warn!(%machine_id, %error, "could not confirm Core firmware control action")
            }
            Err(_) => {
                tracing::warn!(%machine_id, ?wait, "Core firmware control response did not finish before the receipt deadline")
            }
        }
        drop(receipt);
        tokio::time::sleep_until(next_poll).await;
        None
    }
}

async fn handle_firmware_upgrade_action(
    config: &Options,
    machine_id: &MachineId,
    task: Option<sfu::ScoutFirmwareUpgradeTask>,
    instrumentation: &Instrumentation,
    script_poll: FirmwareScriptPoll,
) -> Result<(), CarbideClientError> {
    let task = task.ok_or_else(|| {
        CarbideClientError::GenericError("firmware upgrade action missing task".to_string())
    })?;

    let http_client = reqwest::Client::builder().no_proxy().build().map_err(|e| {
        CarbideClientError::GenericError(format!("failed to build HTTP client: {e}"))
    })?;

    tracing::info!(
        component_type = %task.component_type,
        target_version = %task.target_version,
        "[firmware_upgrade] received upgrade task",
    );

    let (supervisor_config, poll) = script_poll.map_err(|err| match err {
        CarbideClientError::StdIo(error) => {
            CarbideClientError::StdIo(firmware_upgrade::redact_receipt_error(error, &task))
        }
        other => other,
    })?;
    let result = firmware_upgrade::run_or_replay_script(
        &http_client,
        &task,
        &supervisor_config,
        instrumentation,
        poll,
    )
    .await?;

    tracing::info!(
        success = result.success,
        component_type = %task.component_type,
        target_version = %task.target_version,
        exit_code = result.exit_code,
        "[firmware_upgrade] upgrade finished",
    );

    report_firmware_upgrade_status(config, machine_id, task.upgrade_task_id, &result).await?;

    if !result.success {
        return Err(CarbideClientError::GenericError(format!(
            "firmware upgrade failed for component={} version={}: exit_code={} error={}",
            task.component_type, task.target_version, result.exit_code, result.error,
        )));
    }
    Ok(())
}

async fn report_firmware_upgrade_status(
    config: &Options,
    machine_id: &MachineId,
    upgrade_task_id: String,
    result: &firmware_upgrade::FirmwareUpgradeResult,
) -> Result<(), CarbideClientError> {
    let mut client = client::create_forge_client(config).await?;
    let request = tonic::Request::new(rpc_forge::ScoutFirmwareUpgradeStatusRequest {
        machine_id: Some(machine_id.try_into()?),
        success: result.success,
        exit_code: result.exit_code,
        stdout: truncate(&result.stdout, MAX_FIRMWARE_UPGRADE_STATUS_FIELD_SIZE),
        stderr: truncate(&result.stderr, MAX_FIRMWARE_UPGRADE_STATUS_FIELD_SIZE),
        error: truncate(&result.error, MAX_FIRMWARE_UPGRADE_STATUS_FIELD_SIZE),
        upgrade_task_id,
    });
    client.report_scout_firmware_upgrade_status(request).await?;
    Ok(())
}

pub(super) fn truncate(value: &str, limit: usize) -> String {
    if value.len() <= limit {
        return value.to_string();
    }

    if limit < 3 {
        let mut end = limit;
        while !value.is_char_boundary(end) {
            end -= 1;
        }
        return value[..end].to_string();
    }

    let mut end = limit - 2;
    while !value.is_char_boundary(end) {
        end -= 1;
    }
    let mut truncated = String::with_capacity(end + 2);
    truncated.push_str(&value[..end]);
    truncated.push_str("..");
    truncated
}

/// Dispatch Core's MLX actions, publish their observations, and report whether
/// missing firmware work needs a fresh inventory on the normal polling loop.
async fn handle_mlxreport_action(
    config: &Options,
    machine_id: &MachineId,
    mlx_action: fac::MlxAction,
    instrumentation: &Instrumentation,
) -> Option<mlx_device::PendingDeviceReport> {
    let supervisor_config = SupervisorConfig::from_env();
    collect_and_publish_mlx_observations(
        machine_id,
        mlx_action.device_actions,
        supervisor_config.as_ref(),
        Some(config),
        |device| discover_device_with_settlement(device).map(Into::into),
        |request| mlx_device::publish_mlx_observation_report(config, request),
        instrumentation,
    )
    .await
}

/// Publish correlated results and request fresh inventory if a supervisor has
/// no receipt. Core may still be waiting for a previously absent card to return.
pub(super) async fn collect_and_publish_mlx_observations<PublishFuture>(
    machine_id: &MachineId,
    commands: Vec<fac::MlxDeviceAction>,
    supervisor_config: Result<&SupervisorConfig, &SupervisorLaunchError>,
    core_options: Option<&Options>,
    discover: impl FnMut(&str) -> Result<rpc::protos::mlx_device::MlxDeviceInfo, DeviceDiscoveryError>,
    publish: impl FnOnce(PublishMlxObservationReportRequest) -> PublishFuture,
    instrumentation: &Instrumentation,
) -> Option<mlx_device::PendingDeviceReport>
where
    PublishFuture:
        std::future::Future<Output = CarbideClientResult<PublishMlxObservationReportResponse>>,
{
    let report = match supervisor_config {
        Ok(config) => {
            collect_mlx_observations(
                machine_id,
                commands,
                config,
                core_options,
                discover,
                instrumentation,
            )
            .await
        }
        Err(_) => {
            tracing::error!(
                failure_stage = "configuration",
                "cannot reconcile NIC commands: invalid firmware supervisor configuration"
            );
            // Advertised generic commands still need correlated responses when
            // local configuration prevents connection. Legacy work remains
            // deferred, and neither path touches hardware in this branch.
            MlxObservationReport {
                machine_id: Some(*machine_id),
                timestamp: Some(Utc::now().into()),
                observations: commands
                    .into_iter()
                    .filter_map(|action| {
                        let pci_name = &action.pci_name;
                        match action.command.as_ref()? {
                            fac::mlx_device_action::Command::UpdateFirmware(task) => {
                                Some(unavailable_supervisor_observation(
                                    pci_name,
                                    &task.operation_id,
                                    &task.phase_id,
                                ))
                            }
                            fac::mlx_device_action::Command::ObserveFirmwareUpdate(task) => {
                                Some(unavailable_supervisor_observation(
                                    pci_name,
                                    &task.operation_id,
                                    &task.phase_id,
                                ))
                            }
                            fac::mlx_device_action::Command::Lockdown(task) => {
                                Some(mlx_lockdown::lockdown_error_observation(
                                    pci_name,
                                    task,
                                    INVALID_CONFIGURATION_LOCKDOWN,
                                ))
                            }
                            _ => None,
                        }
                    })
                    .collect(),
            }
        }
    };
    // Deferred commands have nothing to report yet. Core rejects an empty
    // report, which would turn an expected wait into a publish failure.
    if report.observations.is_empty() {
        return None;
    }
    let refresh_inventory = report.observations.iter().any(|observation| {
        matches!(
            observation
                .firmware_update_result
                .as_ref()
                .and_then(|result| result.result.as_ref()),
            Some(
                rpc::protos::mlx_device::mlx_device_update_firmware_result::Result::MissingReceipt(
                    _
                )
            )
        )
    });
    let req = PublishMlxObservationReportRequest {
        report: Some(report),
    };
    if let Err(error) = publish(req).await {
        instrumentation.emit(metrics::ScoutMlxOperationFailed::ObservationReportPublish {
            error: error.to_string(),
        });
    }
    refresh_inventory.then_some(mlx_device::PendingDeviceReport::Firmware)
}

// A configuration error can contain credentials, so its text stays local and
// Core gets one of these fixed diagnostics, correlated to the command.
const INVALID_CONFIGURATION_RECEIPT: &str =
    "firmware supervisor configuration is invalid; no authoritative receipt is available";
const INVALID_CONFIGURATION_LOCKDOWN: &str =
    "firmware supervisor configuration is invalid; the lockdown step was not attempted";

fn unavailable_supervisor_observation(
    pci_name: &str,
    operation_id: &str,
    phase_id: &str,
) -> MlxObservation {
    MlxObservation {
        firmware_update_result: Some(mlx_device::firmware_update_request_error(
            pci_name,
            operation_id,
            phase_id,
            rpc::protos::mlx_device::MlxDeviceUpdateFirmwareErrorCode::Unavailable,
            INVALID_CONFIGURATION_RECEIPT,
        )),
        ..Default::default()
    }
}

/// Sequence automatic hardware commands through the shared host mutation claim.
/// Discovery is supplied separately so receipt-only and deferred paths can prove
/// they never probe the card; lockdown steps instead run their own bounded
/// discovery under the claim they take. Direct commands hold the same claim as
/// operator streams and supervisors, including while discovering the selected
/// device.
pub(super) async fn collect_mlx_observations(
    machine_id: &MachineId,
    commands: Vec<fac::MlxDeviceAction>,
    supervisor_config: &SupervisorConfig,
    core_options: Option<&Options>,
    mut discover: impl FnMut(
        &str,
    )
        -> Result<rpc::protos::mlx_device::MlxDeviceInfo, DeviceDiscoveryError>,
    instrumentation: &Instrumentation,
) -> MlxObservationReport {
    let mut report = MlxObservationReport {
        machine_id: Some(*machine_id),
        timestamp: Some(Utc::now().into()),
        observations: Vec::new(),
    };

    for device_action in commands {
        // Generic NIC commands bypass legacy DPA conversion and its discovery.
        // A firmware delivery that passes Scout's input checks reaches the
        // supervisor, which rejects an operation ID reused with different
        // immutable inputs. A handler that defers returns `None`, and the
        // command can run again on a later poll.
        let pci_name = &device_action.pci_name;
        match device_action.command.as_ref() {
            Some(fac::mlx_device_action::Command::UpdateFirmware(task)) => {
                let result =
                    mlx_device::update_firmware(pci_name, task, supervisor_config, core_options)
                        .await;
                report
                    .observations
                    .extend(result.map(|result| MlxObservation {
                        firmware_update_result: Some(result),
                        ..Default::default()
                    }));
                continue;
            }
            Some(fac::mlx_device_action::Command::ObserveFirmwareUpdate(task)) => {
                let result =
                    mlx_device::observe_firmware_update(pci_name, task, supervisor_config).await;
                report
                    .observations
                    .extend(result.map(|result| MlxObservation {
                        firmware_update_result: Some(result),
                        ..Default::default()
                    }));
                continue;
            }
            Some(fac::mlx_device_action::Command::Lockdown(task)) => {
                let observation = mlx_lockdown::handle(pci_name, task, supervisor_config).await;
                report.observations.extend(observation);
                continue;
            }
            _ => {}
        }

        let dpa_cmd = match DpaCommand::try_from(&device_action) {
            Ok(command) => command,
            Err(error) => {
                instrumentation.emit(metrics::ScoutMlxReconciliationFailed::Decode {
                    pci_name: device_action.pci_name,
                    error,
                });
                continue;
            }
        };
        let dev_pci_name = device_action.pci_name;
        if dev_pci_name.is_empty() {
            instrumentation.emit(metrics::ScoutMlxRequestRejected::Reconciliation {});
            continue;
        }

        let observation = match dpa_cmd.op {
            OpCode::Noop => continue,
            OpCode::Lock { key } => with_direct_mlx_device(
                supervisor_config,
                &dev_pci_name,
                &mut discover,
                |dev, access| match mlx_device::lock_device(&dev_pci_name, &key) {
                    Ok(()) => Some(MlxObservation {
                        device_info: Some(dev),
                        lock_status: Some(LockStatus::Locked.into()),
                        ..Default::default()
                    }),
                    Err(e) => {
                        access.observe_error(&e);
                        instrumentation.emit(metrics::ScoutMlxReconciliationFailed::Lock {
                            pci_name: dev_pci_name.clone(),
                            error: e.to_string(),
                        });
                        None
                    }
                },
                instrumentation,
            ),
            OpCode::ApplyFirmware {
                profile,
                operation_id,
            } => {
                match mlx_device::apply_firmware(
                    &dev_pci_name,
                    &operation_id,
                    profile.as_deref().map(|profile| profile.as_ref()),
                    supervisor_config,
                    instrumentation,
                )
                .await
                {
                    Ok(Some(operation)) => {
                        // Core identifies this result by its state-entry ID,
                        // not hardware facts rediscovered during a live update.
                        Some(MlxObservation {
                            firmware_report: operation.report.clone(),
                            firmware_operation: Some(operation),
                            ..Default::default()
                        })
                    }
                    Ok(None) => None,
                    Err(error) => {
                        instrumentation.emit(
                            metrics::ScoutMlxFirmwareSupervisorRequestFailed::failed(
                                dev_pci_name,
                                operation_id,
                                error,
                            ),
                        );
                        None
                    }
                }
            }
            OpCode::ApplyProfile { serialized_profile } => with_direct_mlx_device(
                supervisor_config,
                &dev_pci_name,
                &mut discover,
                |dev, access| {
                    let (profile_name, profile_synced) = mlx_device::apply_profile(
                        &dev_pci_name,
                        serialized_profile,
                        access,
                        instrumentation,
                    );

                    Some(MlxObservation {
                        device_info: Some(dev),
                        profile_name,
                        profile_synced,
                        ..Default::default()
                    })
                },
                instrumentation,
            ),
            OpCode::Unlock { key } => with_direct_mlx_device(
                supervisor_config,
                &dev_pci_name,
                &mut discover,
                |dev, access| match mlx_device::unlock_device(&dev_pci_name, &key) {
                    Ok(()) => Some(MlxObservation {
                        device_info: Some(dev),
                        lock_status: Some(LockStatus::Unlocked.into()),
                        ..Default::default()
                    }),
                    Err(e) => {
                        access.observe_error(&e);
                        instrumentation.emit(metrics::ScoutMlxReconciliationFailed::Unlock {
                            pci_name: dev_pci_name.clone(),
                            error: e.to_string(),
                        });
                        None
                    }
                },
                instrumentation,
            ),
        };
        if let Some(observation) = observation {
            report.observations.push(observation);
        }
    }

    report
}

/// Keep discovery and its following direct command under one atomic claim.
/// A typed execution error reaches the guard before response conversion, so a
/// completed failure releases ownership but unknown process settlement does not.
fn with_direct_mlx_device(
    config: &SupervisorConfig,
    device: &str,
    discover: &mut impl FnMut(
        &str,
    )
        -> Result<rpc::protos::mlx_device::MlxDeviceInfo, DeviceDiscoveryError>,
    execute: impl FnOnce(
        rpc::protos::mlx_device::MlxDeviceInfo,
        &mut mlx_access::DirectMlxAccess,
    ) -> Option<MlxObservation>,
    instrumentation: &Instrumentation,
) -> Option<MlxObservation> {
    let mut access = mlx_access::DirectMlxAccess::acquire_or_defer(config, device)?;
    let observation = match discover(device) {
        Ok(device_info) => execute(device_info, &mut access),
        Err(error) => {
            access.observe_error(&error);
            instrumentation.emit(metrics::ScoutMlxReconciliationFailed::Discover {
                pci_name: device.to_string(),
                error: error.to_string(),
            });
            None
        }
    };
    if let Err(error) = access.finish() {
        tracing::warn!(pci_name = device, %error, "automatic NIC command did not confirm hardware access release");
    }
    observation
}

// Return the tail of the cloud-init output log, up to max_bytes.
//
// A missing or empty log becomes the message rather than an error, because it
// is itself the thing worth reporting: cloud-init never ran.
pub(super) fn get_log_str(max_bytes: usize) -> String {
    let text = match std::fs::read_to_string(CLOUD_INIT_OUTPUT_LOG) {
        Ok(text) => text,
        Err(error) => {
            tracing::warn!(
                path = CLOUD_INIT_OUTPUT_LOG,
                %error,
                "could not read the cloud-init output log"
            );
            return format!("no {CLOUD_INIT_OUTPUT_LOG} present, did cloud-init run?");
        }
    };

    let mut ret_str = String::new();
    for line in text.lines().rev() {
        let line_str = format!("{line}\n");
        ret_str.insert_str(0, &line_str);
        if ret_str.len() > max_bytes {
            break;
        }
    }

    if ret_str.is_empty() {
        return format!("{CLOUD_INIT_OUTPUT_LOG} is present but empty");
    }

    ret_str
}

/// How this boot's cloud-init customization went, as far as `cloud-init
/// status` will say. The failure cases are kept apart because they have
/// different owners: a bad site snippet, an image missing cloud-init, and a
/// wedged cloud-init are not diagnosed the same way.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum CloudInitOutcome {
    Clean,
    NotClean,
    /// `cloud-init` could not be run at all.
    Unavailable,
    /// `cloud-init status --wait` did not return within [`CLOUD_INIT_WAIT_TIMEOUT`].
    TimedOut,
    /// A status value we do not recognize. Not treated as a failure: snippets
    /// are site-wide, so misreading one new string would have every machine in
    /// discovery report an error at once.
    Unknown,
}

/// Classifies `cloud-init status` from the exit code and the bare status value,
/// reading none of the fields cloud-init documents as unstable.
///
/// The exit code is primary (0 success, 1 crashed, 2 recoverable errors); the
/// status string catches the quiet cases, since `disabled` and `not run` both
/// exit 0 while meaning the snippets never applied.
fn classify_cloud_init_status(exit_code: Option<i32>, status_output: &str) -> CloudInitOutcome {
    // `--wait` writes progress dots as it blocks, so a real reply looks like
    // "..status: done". The prefix test stays anchored after stripping them so
    // that "extended_status:" cannot be mistaken for "status:".
    let status = status_output
        .lines()
        .find_map(|line| line.trim_start_matches(['.', ' ']).strip_prefix("status:"))
        .map(str::trim);

    match (exit_code, status) {
        (Some(0), Some("done")) => CloudInitOutcome::Clean,
        (Some(0), Some(status)) if CLOUD_INIT_STATUS_NOT_CLEAN.contains(&status) => {
            CloudInitOutcome::NotClean
        }
        // A non-zero exit is unambiguous whatever the status string says.
        (Some(code), _) if code != 0 => CloudInitOutcome::NotClean,
        // Exit 0 with a status we do not know, no status line at all, or a
        // `cloud-init status` killed by a signal.
        _ => CloudInitOutcome::Unknown,
    }
}

/// Asks cloud-init how this boot's site customization went, logging its full
/// answer locally and returning only a bounded verdict.
pub(super) async fn get_cloud_init_outcome() -> CloudInitOutcome {
    use std::process::Stdio;

    use tokio::process::Command;

    // `--wait` is what orders scout after site customization. It cannot be done
    // with a systemd After=: cloud-final.service is ordered after
    // multi-user.target, so a unit in multi-user ordering after it forms a cycle
    // that systemd breaks by deleting scout's start job.
    //
    // kill_on_drop reaps the child when the timeout below drops the future.
    let child = Command::new("cloud-init")
        .args(["status", "--wait", "--long"])
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .kill_on_drop(true)
        .spawn();

    let child = match child {
        Ok(child) => child,
        Err(error) => {
            tracing::error!(%error, "could not run cloud-init status");
            return CloudInitOutcome::Unavailable;
        }
    };

    let output = match tokio::time::timeout(CLOUD_INIT_WAIT_TIMEOUT, child.wait_with_output()).await
    {
        Ok(Ok(output)) => output,
        Ok(Err(error)) => {
            tracing::error!(%error, "cloud-init status did not run to completion");
            return CloudInitOutcome::Unavailable;
        }
        Err(_elapsed) => {
            tracing::error!(
                timeout_seconds = CLOUD_INIT_WAIT_TIMEOUT.as_secs(),
                "cloud-init did not finish within the wait backstop; continuing without it"
            );
            return CloudInitOutcome::TimedOut;
        }
    };

    let status_output = String::from_utf8_lossy(&output.stdout);
    let stderr = String::from_utf8_lossy(&output.stderr);
    tracing::info!(
        exit_code = ?output.status.code(),
        status_output = %status_output.trim(),
        stderr = %stderr.trim(),
        "cloud-init status",
    );

    classify_cloud_init_status(output.status.code(), &status_output)
}

/// Reports a cloud-init outcome that was not clean, so an ineffective snippet
/// is visible centrally rather than only on this host's console. Must never
/// fail the boot, so everything here is logged and swallowed.
async fn report_cloud_init_outcome(config: &Options, platform: &dyn ScoutPlatform) {
    match platform.cloud_init_outcome().await {
        CloudInitOutcome::Clean => {
            tracing::info!("cloud-init reported a clean boot");
        }
        CloudInitOutcome::Unknown => {
            tracing::warn!(
                "cloud-init reported a status we do not recognize; treating it as unknown \
                 rather than as a failure and not reporting it"
            );
        }
        outcome @ (CloudInitOutcome::NotClean
        | CloudInitOutcome::Unavailable
        | CloudInitOutcome::TimedOut) => {
            let detail = match outcome {
                CloudInitOutcome::Unavailable => {
                    "cloud-init could not be run at all; this image may not have it installed"
                }
                CloudInitOutcome::TimedOut => {
                    "cloud-init did not finish within the wait backstop and may be wedged"
                }
                _ => "cloud-init did not complete cleanly",
            };
            let Some(machine_interface_id) = config.machine_interface_id else {
                tracing::error!(
                    detail,
                    "no machine interface ID to report the failure against"
                );
                return;
            };
            tracing::error!(detail, "reporting the cloud-init failure to the API");
            if let Err(error) =
                logerror_to_carbide(config, platform, machine_interface_id, Some(detail)).await
            {
                tracing::error!(%error, "could not report the cloud-init failure to the API");
            }
        }
    }
}

// Send error string to carbide api to log, indicating that the cloud-init script failed.
// Very similar to report_scout_error below, but is run before discovery is done.
async fn logerror_to_carbide(
    config: &Options,
    platform: &dyn ScoutPlatform,
    machine_interface_id: uuid::Uuid,
    detail: Option<&str>,
) -> eyre::Result<()> {
    // The log tail alone cannot tell a missing cloud-init from a wedged one --
    // both yield the same "no log present" fallback -- so the caller's detail
    // leads. Its length comes out of MAX_ERR_MSG_SIZE, not on top of it.
    let err_str = match detail {
        Some(detail) => {
            let budget = (::rpc::MAX_ERR_MSG_SIZE as usize).saturating_sub(detail.len() + 1);
            format!("{detail}\n{}", platform.log_tail(budget))
        }
        None => platform.log_tail(::rpc::MAX_ERR_MSG_SIZE as usize),
    };
    let request: tonic::Request<ForgeScoutErrorReport> =
        tonic::Request::new(ForgeScoutErrorReport {
            machine_id: None,
            machine_interface_id: Some(machine_interface_id.into()),
            error: err_str,
        });

    let mut client = client::create_forge_client(config).await?;
    let _response = client.report_forge_scout_error(request).await?;

    Ok(())
}

async fn report_scout_error(
    config: &Options,
    machine_id: Option<MachineId>,
    machine_interface_id: Option<uuid::Uuid>,
    error: &impl std::error::Error,
) -> CarbideClientResult<()> {
    let request: tonic::Request<ForgeScoutErrorReport> =
        tonic::Request::new(ForgeScoutErrorReport {
            machine_id,
            machine_interface_id: machine_interface_id.map(|x| x.into()),
            error: format!("{error:#}"), // Alternate representation also prints inner errors
        });

    let mut client = client::create_forge_client(config).await?;
    let _response = client.report_forge_scout_error(request).await?.into_inner();
    Ok(())
}

/// Ask API if we need to do anything after discovery.
async fn query_api(
    config: &Options,
    machine_id: &MachineId,
    action_attempt: u64,
    query_attempt: u64,
) -> CarbideClientResult<rpc_forge::ForgeAgentControlResponse> {
    tracing::info!(
        action_attempt,
        query_attempt,
        "Sending ForgeAgentControlRequest",
    );
    let query = rpc_forge::ForgeAgentControlRequest {
        machine_id: Some(*machine_id),
        nic_firmware_site_cache_supported: config.core_client.is_none(),
    };
    let request = tonic::Request::new(query);
    let mut client = client::create_forge_client(config).await?;
    let response = client.forge_agent_control(request).await?.into_inner();
    let action_str = response
        .action
        .as_ref()
        .map(|a| a.as_str_name())
        .unwrap_or_default();

    tracing::info!(
        action_attempt,
        query_attempt,
        action = %action_str,
        "Received ForgeAgentControlResponse",
    );
    Ok(response)
}

pub(super) async fn query_api_with_retries(
    config: &Options,
    machine_id: &MachineId,
    timings: ScoutTimings,
    control: &RunControl,
) -> CarbideClientResult<Option<rpc_forge::ForgeAgentControlResponse>> {
    const ACTION_RETRIES: u64 = 5;
    for action_attempt in 0..=ACTION_RETRIES {
        let mut query_attempt = 0;
        let controller_response = loop {
            query_attempt += 1;
            let Some(active) = control.enter().await else {
                return Ok(None);
            };
            let response = control
                .cancellation()
                .run_until_cancelled(query_api(config, machine_id, action_attempt, query_attempt))
                .await;
            drop(active);
            match response {
                Some(Ok(response)) => break response,
                Some(Err(error)) if query_attempt <= config.discovery_retries_max as u64 => {
                    tracing::info!(%error, "ForgeAgentControlRequest failed");
                    control
                        .sleep(Duration::from_secs(config.discovery_retry_secs))
                        .await;
                }
                Some(Err(error)) => return Err(error),
                None => return Ok(None),
            }
        };
        if !matches!(controller_response.action, Some(Action::Retry(_))) {
            return Ok(Some(controller_response));
        }
        if action_attempt < ACTION_RETRIES {
            control.sleep(timings.action_retry_interval).await;
        }
    }
    Err(CarbideClientError::GenericError(format!(
        "Retrieved no viable Action for machine {} after {} secs",
        machine_id,
        ACTION_RETRIES * timings.action_retry_interval.as_secs()
    )))
}

fn get_next_certs_check_datetime() -> CarbideClientResult<DateTime<Utc>> {
    let Some(next_certs_check_time) = Utc::now().checked_add_days(Days::new(1)) else {
        return Err(CarbideClientError::GenericError(
            "Could not obtain next certs check time".to_string(),
        ));
    };
    Ok(next_certs_check_time)
}

fn is_time_to_check_certs_expiry(next_check_time: DateTime<Utc>) -> bool {
    let now = Utc::now();
    let diff = next_check_time - now;
    if diff < TimeDelta::minutes(2) {
        tracing::info!(
            %now,
            %next_check_time,
            "Time to check certificate expiry",
        );
        return true;
    }
    false
}

fn check_certs_validity(client_cert_path: &str) -> CarbideClientResult<bool> {
    tracing::info!("Checking if client certs are going to expire soon ...");
    let mut ca_file = File::open(client_cert_path).map_err(CarbideClientError::StdIo)?;

    let mut ca_file_bytes: Vec<u8> = Vec::new();
    ca_file
        .read_to_end(&mut ca_file_bytes)
        .map_err(CarbideClientError::StdIo)?;

    let ca_file_bytes_der = {
        // convert pem to der to normalize
        let res = parse_x509_pem(&ca_file_bytes);
        match res {
            Ok((rem, pem)) => {
                if !rem.is_empty() && (pem.label != *"CERTIFICATE") {
                    return Err(CarbideClientError::GenericError(
                        "PEM certificate validation failed".to_string(),
                    ));
                }

                pem.contents
            }
            _ => {
                return Err(CarbideClientError::GenericError(
                    "Could not parse PEM certificate".to_string(),
                ));
            }
        }
    };

    // create the certificate
    let ca_cert = X509Certificate::from_der(&ca_file_bytes_der)
        .map_err(|e| CarbideClientError::GenericError(format!("Could not parse CA cert: {e}")))?
        .1;

    // if not after timestamp is less than two days away, initiate certs regen
    let not_after = ca_cert.validity.not_after.timestamp();
    if let Some(not_after_datetime) = DateTime::from_timestamp(not_after, 0) {
        let now = Utc::now();
        let diff = not_after_datetime - now;
        if diff < TimeDelta::days(2) {
            tracing::info!(
                %now,
                %not_after_datetime,
                "Certificate expires soon; triggering regeneration",
            );
            Ok(true)
        } else {
            tracing::info!(
                %now,
                %not_after_datetime,
                "Certificate does not expire soon; skipping regeneration",
            );
            Ok(false)
        }
    } else {
        Err(CarbideClientError::GenericError(format!(
            "Could not parse NotAfter timestamp: {not_after}"
        )))
    }
}

#[cfg(test)]
mod tests {
    use carbide_instrument::testing::capture_logs_async;
    use clap::Parser;
    use tokio_util::sync::CancellationToken;

    use super::*;

    /// Scout's action dispatcher passes the discovery kind and Core's option ROM
    /// choice through the platform seam.
    /// Stop after preparation so this wiring proof needs neither hardware nor a Core server.
    #[tokio::test]
    async fn discovery_dispatch_preserves_the_requested_preparation() {
        use std::sync::Mutex;

        use carbide_host_support::lldp_collector::{LldpCollectorResult, LldpNeighbor};
        use carbide_uuid::machine_validation::MachineValidationId;

        struct DiscoveryPlatform(Mutex<Vec<(discovery::DiscoveryKind, NicOptionRom)>>);

        #[async_trait::async_trait]
        impl ScoutPlatform for DiscoveryPlatform {
            fn inventory(&self) -> CarbideClientResult<rpc::DiscoveryInfo> {
                unreachable!("registration must follow successful preparation")
            }

            fn is_host(&self) -> bool {
                unreachable!("discovery preparation belongs to the platform")
            }

            fn has_tpm(&self, _: &str) -> bool {
                unreachable!("registration must follow successful preparation")
            }

            fn reboot_reported(&self) -> bool {
                unreachable!("discovery does not report a reboot")
            }

            fn mark_reboot_reported(&self) -> std::io::Result<()> {
                unreachable!("discovery does not report a reboot")
            }

            fn log_tail(&self, _: usize) -> String {
                unreachable!("discovery does not collect logs")
            }

            async fn cloud_init_outcome(&self) -> CloudInitOutcome {
                unreachable!("discovery does not query cloud-init")
            }

            async fn lldp_neighbors(&self) -> LldpCollectorResult<Vec<LldpNeighbor>> {
                unreachable!("discovery does not collect LLDP")
            }

            async fn prepare_discovery(
                &self,
                _: &str,
                kind: discovery::DiscoveryKind,
                option_rom: NicOptionRom,
            ) -> CarbideClientResult<()> {
                self.0.lock().unwrap().push((kind, option_rom));
                Err(CarbideClientError::GenericError(
                    "preparation test stop".into(),
                ))
            }

            async fn cleanup(
                &self,
                _: &MachineId,
                _: NicOptionRom,
                _: &Instrumentation,
            ) -> CarbideClientResult<rpc_forge::MachineCleanupInfo> {
                unreachable!("discovery must not run RESET cleanup")
            }

            async fn validate(
                &self,
                _: &Options,
                _: &MachineId,
                _: MachineValidationId,
                _: fac::MachineValidation,
                _: &Instrumentation,
            ) -> CarbideClientResult<()> {
                unreachable!("discovery does not start machine validation")
            }
        }

        let config = Options::parse_from(["forge-scout"]);
        let machine_id = "fm100ht038bg3qsho433vkg684heguv282qaggmrsh2ugn1qk096n2c6hcg"
            .parse()
            .unwrap();
        for (action, expected) in [
            // Ordinary discovery must retain the original platform preparation.
            (
                Action::discovery(),
                (discovery::DiscoveryKind::Initial, NicOptionRom::Keep),
            ),
            // Core's request to disable the option ROM must reach preparation.
            (
                Action::Discovery(fac::Discovery {
                    disable_host_nic_option_rom: true,
                }),
                (discovery::DiscoveryKind::Initial, NicOptionRom::Disable),
            ),
            // Post-flash discovery must reach the parameter-preserving preparation.
            (
                Action::Rediscovery(fac::Discovery::default()),
                (
                    discovery::DiscoveryKind::AfterFirmwareUpdate,
                    NicOptionRom::Keep,
                ),
            ),
        ] {
            let platform = DiscoveryPlatform(Mutex::default());
            let error = handle_action(
                action,
                &machine_id,
                uuid::Uuid::nil(),
                ActionContext {
                    config: &config,
                    platform: &platform,
                    instrumentation: &Instrumentation::noop(),
                },
                None,
                Some(&mut discovery::DiscoveryAction::default()),
                &mut None,
            )
            .await
            .unwrap_err();
            assert!(
                matches!(error, CarbideClientError::GenericError(ref message) if message == "preparation test stop"),
                "{expected:?}: preparation failure must stop registration: {error}",
            );
            assert_eq!(*platform.0.lock().unwrap(), [expected]);
        }
    }

    /// A controller Retry must query again with the same advertised capabilities.
    #[tokio::test]
    async fn control_retry_preserves_site_cache_support() {
        use std::sync::{Arc, Mutex};

        use axum::body::Body;
        use axum::extract::{Request, State};
        use axum::routing::post;
        use rcgen::{CertificateParams, KeyPair, SanType};
        use tokio_stream::wrappers::TcpListenerStream;
        use tonic::transport::{Identity, Server, ServerTlsConfig};

        struct Unary<F>(F);

        impl<Req, Resp, F> tonic::server::UnaryService<Req> for Unary<F>
        where
            F: Fn(Req) -> Resp,
            Req: Send + 'static,
            Resp: Send + 'static,
        {
            type Response = Resp;
            type Future = std::future::Ready<Result<tonic::Response<Resp>, tonic::Status>>;

            fn call(&mut self, request: tonic::Request<Req>) -> Self::Future {
                std::future::ready(Ok(tonic::Response::new((self.0)(request.into_inner()))))
            }
        }

        tokio::time::timeout(Duration::from_secs(10), async {
            rustls::crypto::aws_lc_rs::default_provider()
                .install_default()
                .ok();
            let directory = tempfile::tempdir().expect("Scout control identity directory");
            let key = KeyPair::generate().expect("Scout control identity key");
            let mut params = CertificateParams::new(vec!["localhost".into()]).unwrap();
            params.subject_alt_names.push(SanType::URI(
                "spiffe://test/machine/firmware".try_into().unwrap(),
            ));
            let certificate = params.self_signed(&key).expect("Scout control certificate");
            let write = |name: &str, contents: &str| {
                let path = directory.path().join(name);
                std::fs::write(&path, contents).expect("write Scout identity");
                path.to_string_lossy().into_owned()
            };
            let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
            let address = listener.local_addr().unwrap();
            let mut options = Options::parse_from([
                "forge-scout",
                &format!("--api=https://localhost:{}", address.port()),
            ]);
            options.root_ca = write("ca.pem", &certificate.pem());
            options.client_cert = write("client.pem", &certificate.pem());
            options.client_key = write("key.pem", &key.serialize_pem());
            let polls = Arc::new(Mutex::new(Vec::new()));
            let routes = axum::Router::new()
                .route(
                    rpc::service_path!("Version"),
                    post(|request: Request| async move {
                        tonic::server::Grpc::new(tonic_prost::ProstCodec::default())
                            .unary(
                                Unary(|_: rpc_forge::VersionRequest| {
                                    rpc_forge::BuildInfo::default()
                                }),
                                request,
                            )
                            .await
                            .map(Body::new)
                    }),
                )
                .route(
                    rpc::service_path!("ForgeAgentControl"),
                    post(
                        |State(polls): State<
                            Arc<Mutex<Vec<rpc_forge::ForgeAgentControlRequest>>>,
                        >,
                         request: Request| async move {
                            tonic::server::Grpc::new(tonic_prost::ProstCodec::default())
                                .unary(
                                    Unary(move |poll: rpc_forge::ForgeAgentControlRequest| {
                                        let mut polls = polls.lock().unwrap();
                                        polls.push(poll);
                                        if polls.len() == 1 {
                                            rpc_forge::ForgeAgentControlResponse::retry()
                                        } else {
                                            rpc_forge::ForgeAgentControlResponse::default()
                                        }
                                    }),
                                    request,
                                )
                                .await
                                .map(Body::new)
                        },
                    ),
                )
                .with_state(polls.clone());
            let cancel = CancellationToken::new();
            let server = tokio::spawn(
                Server::builder()
                    .tls_config(
                        ServerTlsConfig::new()
                            .identity(Identity::from_pem(certificate.pem(), key.serialize_pem())),
                    )
                    .unwrap()
                    .add_routes(routes.into())
                    .serve_with_incoming_shutdown(
                        TcpListenerStream::new(listener),
                        cancel.clone().cancelled_owned(),
                    ),
            );
            let machine_id = "fm100ht038bg3qsho433vkg684heguv282qaggmrsh2ugn1qk096n2c6hcg"
                .parse()
                .unwrap();
            let (response, script_poll) = FirmwareScriptLookup::default()
                .poll(
                    &options,
                    &machine_id,
                    ScoutTimings {
                        action_retry_interval: Duration::ZERO,
                        ..Default::default()
                    },
                    None,
                    &RunControl::default(),
                )
                .await
                .expect("actual Scout control poll")
                .expect("ordinary action needs no firmware receipt");
            assert_eq!(response, rpc_forge::ForgeAgentControlResponse::default());
            assert!(script_poll.is_none());
            assert_eq!(
                *polls.lock().unwrap(),
                vec![
                    rpc_forge::ForgeAgentControlRequest {
                        machine_id: Some(machine_id),
                        nic_firmware_site_cache_supported: true,
                    };
                    2
                ]
            );
            cancel.cancel();
            server.await.unwrap().unwrap();
        })
        .await
        .expect("Scout capability advertisement is independently bounded");
    }

    /// Invalid local configuration still produces a correlated error for every
    /// generic command. Legacy work defers without discovery, and neither
    /// response nor logs may expose a configuration value that could contain
    /// credentials.
    #[tokio::test]
    async fn invalid_supervisor_configuration_reports_generic_commands_without_hardware_or_secrets()
    {
        use std::env::VarError;
        use std::ffi::OsString;
        use std::os::unix::ffi::OsStringExt;

        use rpc::protos::mlx_device as pb;
        use rpc::protos::mlx_device::mlx_device_update_firmware_result::Result as UpdateResult;

        let machine_id = "fm100ht038bg3qsho433vkg684heguv282qaggmrsh2ugn1qk096n2c6hcg"
            .parse()
            .unwrap();
        let pci_name = "0001:03:00.1";
        let task = fac::MlxDeviceUpdateFirmware {
            operation_id: "nic-update-config-failure".into(),
            phase_id: "firmware-phase".into(),
            profile: Some(pb::FirmwareFlasherProfile {
                firmware_spec: Some(pb::FirmwareSpec {
                    part_number: "test-part".into(),
                    psid: "test-psid".into(),
                    version: "2.0".into(),
                }),
                flash_spec: Some(pb::FlashSpec {
                    firmware_url: "https://firmware.example/image.bin".into(),
                    ..Default::default()
                }),
                flash_options: None,
            }),
            expected_digests: Some(pb::FirmwareArtifactDigests {
                image_sha256: "00".repeat(32),
                configuration_sha256: None,
            }),
            ..Default::default()
        };
        let observe_task = fac::MlxDeviceObserveFirmwareUpdate {
            delivery_mode: Default::default(),
            operation_id: "nic-observe-config-failure".into(),
            phase_id: task.phase_id.clone(),
            profile: task.profile.clone(),
            expected_digests: task.expected_digests.clone(),
            expected_device: None,
        };
        let lockdown_task = fac::MlxDeviceLockdown {
            controller_state_version: "lockdown-state-version".into(),
            expected_device: Some(pb::MlxDeviceSelector {
                identity: Some(pb::mlx_device_selector::Identity::BaseGuid(
                    "fixture-guid".into(),
                )),
            }),
            request: Some(fac::mlx_device_lockdown::Request::Unlock(
                fac::MlxDeviceUnlock {
                    key: "0123456789abcdef".into(),
                },
            )),
        };
        let commands = vec![
            fac::MlxDeviceAction {
                pci_name: pci_name.into(),
                command: Some(fac::mlx_device_action::Command::UpdateFirmware(
                    task.clone(),
                )),
            },
            fac::MlxDeviceAction {
                pci_name: pci_name.into(),
                command: Some(fac::mlx_device_action::Command::ObserveFirmwareUpdate(
                    observe_task.clone(),
                )),
            },
            // This command would probe hardware if invalid configuration fell
            // back to the ordinary direct-access path.
            fac::MlxDeviceAction {
                pci_name: "03:00.0".into(),
                command: Some(fac::mlx_device_action::Command::Lock(fac::MlxDeviceLock {
                    key: "0123456789abcdef".into(),
                })),
            },
            // A lockdown step never reaches the claim or discovery either, so its
            // answer cannot depend on a card Scout did not query.
            fac::MlxDeviceAction {
                pci_name: pci_name.into(),
                command: Some(fac::mlx_device_action::Command::Lockdown(
                    lockdown_task.clone(),
                )),
            },
        ];
        let configuration_error = SupervisorLaunchError::Environment(VarError::NotUnicode(
            OsString::from_vec(
                b"https://operator:configuration-secret@config.example.invalid/?token=private-token\xff"
                    .to_vec(),
            ),
        ));
        let mut published = None;
        let (refresh_inventory, logs) = capture_logs_async(collect_and_publish_mlx_observations(
            &machine_id,
            commands,
            Err(&configuration_error),
            None,
            |_| panic!("invalid configuration must not discover hardware"),
            |request| {
                published = Some(request);
                std::future::ready(Ok(PublishMlxObservationReportResponse::default()))
            },
            &carbide_instrument::Instrumentation::noop(),
        ))
        .await;
        assert!(
            refresh_inventory.is_none(),
            "configuration failures do not request inventory"
        );

        let report = published
            .expect("generic configuration failure must be published")
            .report
            .unwrap();
        assert_eq!(report.machine_id, Some(machine_id));
        let update_error = |operation_id: String| MlxObservation {
            firmware_update_result: Some(pb::MlxDeviceUpdateFirmwareResult {
                operation_id,
                phase_id: task.phase_id.clone(),
                pci_name: pci_name.into(),
                result: Some(UpdateResult::Error(pb::MlxDeviceUpdateFirmwareError {
                    code: pb::MlxDeviceUpdateFirmwareErrorCode::Unavailable.into(),
                    diagnostic: INVALID_CONFIGURATION_RECEIPT.into(),
                })),
            }),
            ..Default::default()
        };
        assert_eq!(
            report.observations,
            vec![
                update_error(task.operation_id.clone()),
                update_error(observe_task.operation_id),
                MlxObservation {
                    lockdown_result: Some(pb::MlxDeviceLockdownResult {
                        controller_state_version: lockdown_task.controller_state_version,
                        pci_name: pci_name.into(),
                        expected_device: lockdown_task.expected_device,
                        result: Some(pb::mlx_device_lockdown_result::Result::Error(
                            INVALID_CONFIGURATION_LOCKDOWN.into(),
                        )),
                    }),
                    ..Default::default()
                },
            ]
        );
        let configuration_failure = logs
            .iter()
            .find(|log| {
                log.message
                    == "cannot reconcile NIC commands: invalid firmware supervisor configuration"
            })
            .expect("configuration failure is logged");
        assert_eq!(configuration_failure.level, tracing::Level::ERROR);
        assert_eq!(
            configuration_failure.field("failure_stage"),
            Some("configuration")
        );
        for secret in [
            "configuration-secret",
            "private-token",
            "config.example.invalid",
        ] {
            assert!(
                logs.iter().all(|log| {
                    !log.message.contains(secret)
                        && log.fields.iter().all(|(_, value)| !value.contains(secret))
                }),
                "configuration value leaked into logs: {secret}"
            );
        }
    }

    #[tokio::test]
    async fn registration_error_is_preserved_when_reporting_fails() {
        // URI parsing fails before the reporter reads credentials or connects.
        let config = Options::try_parse_from(["forge-scout", "--api=not a valid URI"])
            .expect("scout options");
        let registration_error =
            CarbideClientError::RegistrationError(registration::RegistrationError::TransportError(
                "registration connection failed".into(),
            ));
        let expected_message = registration_error.to_string();

        let (error, logs) =
            capture_logs_async(report_registration_error(&config, registration_error)).await;

        assert_eq!(error.to_string(), expected_message);
        assert!(matches!(
            error.downcast_ref::<CarbideClientError>(),
            Some(CarbideClientError::RegistrationError(
                registration::RegistrationError::TransportError(message)
            )) if message == "registration connection failed"
        ));
        let report_failure = logs
            .iter()
            .find(|log| log.message == "Failed to report registration error")
            .expect("secondary reporting failure is logged");
        assert_eq!(report_failure.level, tracing::Level::ERROR);
        let report_error = report_failure
            .field("error")
            .expect("reporting error field");
        assert!(report_error.contains("invalid URI"));
        assert!(report_error.contains(&config.api));
    }

    /// The exit code decides, the status string catches the exit-0 cases that
    /// still mean nothing applied, and anything unfamiliar is unknown rather
    /// than a failure.
    #[test]
    fn cloud_init_status_is_classified_conservatively() {
        struct Case {
            scenario: &'static str,
            exit_code: Option<i32>,
            output: &'static str,
            expect: CloudInitOutcome,
        }

        let cases = [
            Case {
                scenario: "clean run",
                exit_code: Some(0),
                output: "status: done\nextended_status: done\nboot_status_code: enabled-by-kernel-cmdline\n",
                expect: CloudInitOutcome::Clean,
            },
            // Verbatim shape of a real reply: `--wait` prints a dot per poll,
            // so the first line does not begin with "status:".
            Case {
                scenario: "clean run behind the progress dots --wait prints",
                exit_code: Some(0),
                output: "..status: done\nextended_status: done\nboot_status_code: enabled-by-generator\nerrors: []\nrecoverable_errors: {}\n",
                expect: CloudInitOutcome::Clean,
            },
            Case {
                scenario: "dots on their own line",
                exit_code: Some(0),
                output: "....\nstatus: done\n",
                expect: CloudInitOutcome::Clean,
            },
            Case {
                scenario: "extended_status must never be read as status",
                exit_code: Some(0),
                output: "extended_status: degraded done\n",
                expect: CloudInitOutcome::Unknown,
            },
            Case {
                scenario: "degraded still reads done, and the exit code is what flags it",
                exit_code: Some(2),
                output: "status: done\nextended_status: degraded done\n",
                expect: CloudInitOutcome::NotClean,
            },
            Case {
                scenario: "crashed",
                exit_code: Some(1),
                output: "status: error\n",
                expect: CloudInitOutcome::NotClean,
            },
            Case {
                scenario: "disabled exits 0, so the status string is load-bearing",
                exit_code: Some(0),
                output: "status: disabled\n",
                expect: CloudInitOutcome::NotClean,
            },
            Case {
                scenario: "never ran",
                exit_code: Some(0),
                output: "status: not run\n",
                expect: CloudInitOutcome::NotClean,
            },
            Case {
                scenario: "a status value we have never seen is not a failure",
                exit_code: Some(0),
                output: "status: reticulating\n",
                expect: CloudInitOutcome::Unknown,
            },
            Case {
                scenario: "output with no status line at all",
                exit_code: Some(0),
                output: "something entirely different\n",
                expect: CloudInitOutcome::Unknown,
            },
            Case {
                scenario: "killed by a signal tells us nothing about cloud-init",
                exit_code: None,
                output: "",
                expect: CloudInitOutcome::Unknown,
            },
        ];

        for case in cases {
            assert_eq!(
                classify_cloud_init_status(case.exit_code, case.output),
                case.expect,
                "case '{}' failed",
                case.scenario,
            );
        }
    }

    /// A missing log is reported as a message, not raised as an error.
    #[test]
    fn missing_cloud_init_log_becomes_the_message() {
        if !std::path::Path::new(CLOUD_INIT_OUTPUT_LOG).exists() {
            assert_eq!(
                get_log_str(::rpc::MAX_ERR_MSG_SIZE as usize),
                format!("no {CLOUD_INIT_OUTPUT_LOG} present, did cloud-init run?"),
            );
        }
    }

    #[test]
    fn truncate_handles_short_long_and_utf8_values() {
        // Short values are preserved unchanged.
        assert_eq!(truncate("ok", MAX_FIRMWARE_UPGRADE_STATUS_FIELD_SIZE), "ok");

        // Long values are capped and marked as truncated.
        let value = "x".repeat(MAX_FIRMWARE_UPGRADE_STATUS_FIELD_SIZE + 100);
        let truncated = truncate(&value, MAX_FIRMWARE_UPGRADE_STATUS_FIELD_SIZE);
        assert_eq!(truncated.len(), MAX_FIRMWARE_UPGRADE_STATUS_FIELD_SIZE);
        assert!(truncated.ends_with(".."));

        // Multi-byte characters are never split.
        let value = "é".repeat(MAX_FIRMWARE_UPGRADE_STATUS_FIELD_SIZE);
        let truncated = truncate(&value, MAX_FIRMWARE_UPGRADE_STATUS_FIELD_SIZE);
        assert!(truncated.len() <= MAX_FIRMWARE_UPGRADE_STATUS_FIELD_SIZE);
        assert!(truncated.ends_with(".."));

        // Degenerate limits still respect the requested size.
        assert_eq!(truncate("hello", 0), "");
        assert_eq!(truncate("hello", 1), "h");
        assert_eq!(truncate("é", 1), "");
    }
}
