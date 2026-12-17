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
use std::borrow::Cow;
use std::collections::{HashMap, VecDeque};
use std::fmt::{Display, Formatter};
use std::net::Ipv4Addr;
use std::sync::{Arc, RwLock};
use std::time::Duration;

use bmc_mock::injection::InjectionStore;
use bmc_mock::{
    ActionError, BmcEvent, BmcEventEffect, BmcState, Callbacks, DeviceEffect, DpuOsImage,
    HostnameQuerying, MachineInfo, ResourceResetType,
};
use carbide_network::virtualization::build_dual_stack_list;
use carbide_uuid::machine::{DpuMachineId, InvalidMachineType, MachineId, MachineInterfaceId};
use nv_redfish::schema::resource::PowerState;
use rpc::forge::{
    ForgeAgentControlResponse, MachineArchitecture, MachineDiscoveryResult,
    ManagedHostNetworkConfigResponse,
};
use rpc::forge_agent_control_response::Action;
use serde::{Deserialize, Serialize};
use tokio::sync::{mpsc, oneshot};
use tokio::time::Instant;
use tpm_mock::Tpm;
use uuid::Uuid;

use crate::api_client::{ClientApiError, DpuNetworkStatusArgs, MockDiscoveryData};
use crate::bmc_mock_wrapper::{BmcCommand, BmcDhcpRecovery, BmcMockWrapper, BmcMockWrapperHandle};
use crate::config::{MachineATronContext, MachineConfig};
use crate::dhcp_wrapper::{
    DhcpRelayError, DhcpRelayResult, DhcpRequestInfo, DhcpRequester, DhcpResponseInfo,
    DpuDhcpRelay, vendor_class,
};
use crate::expected_inventory::pushback_delay;
use crate::lifecycle_timings::{LifecycleTimings, PlatformTimingProfile};
use crate::machine_fsm::{Action as FsmAction, DhcpType, Event, MachineFsm, Timer};
use crate::machine_state_machine::MachineStateError::MissingMachineId;
use crate::machine_utils::{
    PxeBootTarget, PxeError, PxeResponse, forge_agent_control, get_validation_id,
    send_pxe_boot_request,
};
use crate::run_jitter::{first_run_offset, jitter_interval};
use crate::tenant_network::TenantNetworkConfig;
use crate::tpm::{EkCertificate, TpmIdentity};
use crate::{
    BootTpm, Guid, InfinibandPortState, PersistedDevice, PersistedDpuMachine, scout_stream,
};

type DpuDhcpRelayHandle = oneshot::Sender<()>;

/// Abandon queued work for the current boot when the machine powers off or
/// cycles. A retrying in-band action would otherwise block the power-change
/// cleanup and timer queued behind it.
///
/// BMC initialization remains valid because the BMC stays powered independently
/// of the machine. Preserve an existing power-off cleanup in case another power
/// change arrives before that action runs.
fn abandon_machine_actions_on_power_change(
    actions: &mut VecDeque<FsmAction>,
    preserve_dhcp_retry: bool,
) {
    actions.retain(|action| match action {
        FsmAction::SetupBmc
        | FsmAction::ConsoleOutputStop
        | FsmAction::Dhcp(DhcpType::Bmc)
        | FsmAction::CleanupOnPowerOff => true,
        FsmAction::ScheduleDhcpRetry { .. } | FsmAction::CancelDhcpRetry => preserve_dhcp_retry,
        FsmAction::SetTimer(
            Timer::PowerCycle
            | Timer::MachineOn
            | Timer::OsReady
            | Timer::PowerOffGraceful
            | Timer::ScoutAgentControlPoll
            | Timer::DpuAgentControlPoll,
        )
        | FsmAction::Dhcp(DhcpType::Machine)
        | FsmAction::PxeBootRequest
        | FsmAction::InitialDiscoveryRequest(_)
        | FsmAction::AgentControlRequest(_)
        | FsmAction::DpuAgentNetworkObservation
        | FsmAction::ConsoleOutputStart
        | FsmAction::AdoptBmcDpuOs
        | FsmAction::BmcEvent(BmcEvent::PowerOn | BmcEvent::BootCompleted) => false,
    });
}

fn direct_dhcp_relay_address(
    is_host: bool,
    underlay_relay_address: Ipv4Addr,
    host_inband_relay_address: Option<Ipv4Addr>,
) -> Ipv4Addr {
    if is_host {
        host_inband_relay_address.unwrap_or(underlay_relay_address)
    } else {
        underlay_relay_address
    }
}

fn resolve_pxe_boot(
    pxe_response: PxeResponse,
    installed_os: OsImage,
) -> Result<(OsImage, Option<MachineInterfaceId>), MachineStateError> {
    let os_image = match pxe_response.boot_target {
        PxeBootTarget::Exit => installed_os,
        PxeBootTarget::Scout => OsImage::Scout,
        PxeBootTarget::DpuAgent => OsImage::DpuAgent,
    };

    match pxe_response.machine_interface_id {
        None if os_image != OsImage::None => Err(MachineStateError::MissingInterfaceId),
        machine_interface_id => Ok((os_image, machine_interface_id)),
    }
}

/// Wait before a DPU network observation that nico-api admission control
/// rejected is sent again: `poll_interval` or the advertised pushback, whichever
/// is longer, as the DPU agent keeps its fetch interval after a failed periodic
/// fetch. `None` for any other failure.
fn admission_rejection_wait(
    error: &MachineStateError,
    poll_interval: Duration,
) -> Option<Duration> {
    let MachineStateError::ClientApi(api_error) = error else {
        return None;
    };
    pushback_delay(api_error).map(|pushback| pushback.max(poll_interval))
}

/// Installed OS a machine starts with. A DPF-managed DPU without a recorded OS gets the
/// DPU agent image: DPF writes the BFB before NICo first answers its PXE request with
/// EXIT, so the simulated disk must already be bootable.
fn initial_installed_os(is_dpu: bool, dpf_enabled: bool, recorded: OsImage) -> OsImage {
    match recorded {
        OsImage::None if is_dpu && dpf_enabled => OsImage::DpuAgent,
        recorded => recorded,
    }
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum ScoutDiscoveryKind {
    Initial,
    AfterFirmwareUpdate,
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum ScoutDiscovery {
    Prepared(ScoutDiscoveryKind),
    Registered(ScoutDiscoveryKind),
}

/// MachineStateMachine (yo dawg) models the state machine of a machine endpoint
///
/// This code is in common between DPUs and Hosts.(ie. anything that has a BMC, boots via DHCP, can
/// receive PXE instructions, etc.)
pub(super) struct MachineStateMachine {
    pub(super) live_state: Arc<RwLock<LiveState>>,
    pub(super) mat_host_id: Uuid,
    pub(super) installed_os: OsImage,
    /// The BMC's DPU OS generation that `installed_os` reflects. A different
    /// value on the BMC means a BFB install landed there.
    dpu_os_generation: u64,

    fsm: MachineFsm,
    bmc_mock: Option<Arc<BmcMockWrapperHandle>>,
    bmc_state: Option<BmcState<LiveStateCallbacks>>,
    bmc_recovery: BmcDhcpRecovery,
    bmc_injection: Arc<InjectionStore>,
    power_cycle_deadline: Option<Instant>,
    /// The command completed by the next PowerOn observation. Cancelled power
    /// transitions discard it; an ordinary startup has no originating command.
    power_on_command: Option<ResourceResetType>,
    machine_on_deadline: Option<Instant>,
    /// `Timer::OsReady`: the booting host asks for DHCP when this passes.
    os_ready_deadline: Option<Instant>,
    /// `Timer::PowerOffGraceful`: a graceful shutdown completes when this passes.
    power_off_deadline: Option<Instant>,
    agent_polling_deadline: Option<(Instant, Timer)>,
    /// Earliest time to send again a DPU network observation that nico-api
    /// admission control rejected. An earlier wake-up leaves it queued.
    network_observation_retry_at: Option<Instant>,
    /// Spreads a fleet that starts together over the idle interval.
    first_run_delay: Option<Duration>,
    bmc_dhcp_info: Option<DhcpResponseInfo>,
    machine_dhcp_info: Option<DhcpResponseInfo>,
    machine_interface_id: Option<MachineInterfaceId>,
    dhcp_retry_deadline: Option<Instant>,
    machine_discovery_result: Option<MachineDiscoveryResult>,
    scout_discovery: Option<ScoutDiscovery>,

    actions: VecDeque<FsmAction>,
    machine_info: MachineInfo,
    bmc_command_channel: mpsc::UnboundedSender<BmcCommand>,
    config: Arc<MachineConfig>,
    resolved_timings: LifecycleTimings,
    app_context: Arc<MachineATronContext>,
    dpu_dhcp_relay: Option<DpuDhcpRelay>,
    dpu_dhcp_relay_handle: Option<DpuDhcpRelayHandle>,
    scout_stream: Option<scout_stream::Handle>,
}

#[derive(Debug, Clone)]
pub(super) struct LiveStateCallbacks {
    state: Arc<RwLock<LiveState>>,
    command_channel: mpsc::UnboundedSender<BmcCommand>,
    #[cfg(test)]
    reset_admission: Option<Arc<tokio::sync::Semaphore>>,
}

impl LiveStateCallbacks {
    pub(super) fn new(
        state: Arc<RwLock<LiveState>>,
        command_channel: mpsc::UnboundedSender<BmcCommand>,
    ) -> Self {
        Self {
            state,
            command_channel,
            #[cfg(test)]
            reset_admission: None,
        }
    }

    pub(crate) fn set_power_state(&self, reset_type: ResourceResetType) -> Result<(), ActionError> {
        bmc_mock::validate_power_reset(self.state.read().unwrap().power_state, reset_type)?;
        self.command_channel
            .send(BmcCommand::SetSystemPower {
                request: reset_type,
                reply: None,
            })
            .map_err(|err| ActionError::Internal(eyre::eyre!(err.to_string())))
    }
}

impl Callbacks for LiveStateCallbacks {
    async fn computer_system_reset(
        &self,
        reset_type: ResourceResetType,
    ) -> Result<(), ActionError> {
        self.set_power_state(reset_type)?;
        #[cfg(test)]
        if let Some(gate) = &self.reset_admission {
            let _permit = gate
                .acquire()
                .await
                .map_err(|_| ActionError::Internal(eyre::eyre!("test restart admission closed")))?;
        }
        Ok(())
    }

    async fn device_effect(&self, effect: DeviceEffect) -> Result<(), ActionError> {
        let (reply, response) = oneshot::channel();
        let wait = matches!(&effect, DeviceEffect::ResetBmcToDefaults(_));
        self.command_channel
            .send(BmcCommand::DeviceEffect {
                effect,
                reply: wait.then_some(reply),
            })
            .map_err(|err| ActionError::Internal(eyre::eyre!(err.to_string())))?;
        if wait {
            response
                .await
                .map_err(|err| ActionError::Internal(eyre::eyre!(err.to_string())))?
        } else {
            Ok(())
        }
    }

    fn state_refresh_indication(&self) {
        self.command_channel
            .send(BmcCommand::StateRefreshIndication)
            .ok();
    }
}

#[derive(Debug, Clone)]
struct LiveStateHostnameQuery(Arc<RwLock<LiveState>>);

impl HostnameQuerying for LiveStateHostnameQuery {
    fn get_hostname(&'_ self) -> Cow<'_, str> {
        self.0
            .read()
            .unwrap()
            .observed_machine_id
            .as_ref()
            .map(|id| Cow::Owned(id.to_string()))
            .unwrap_or(Cow::Borrowed("localhost"))
    }
}

/// Represents state which changes over time with this machine. This is kept in an `Arc<RwLock>` so
/// that callers can query it at any time. It is updated after every state transition.
#[derive(Debug)]
pub(super) struct LiveState {
    pub(super) is_up: bool,
    pub(super) power_state: PowerState, // Latest power observation from the machine FSM.
    /// Applied AC power drops in this actor's lifetime, independent of ordinary ForceOff.
    pub(super) aux_power_cycle_generation: u64,
    pub(super) observed_machine_id: Option<MachineId>,
    pub(super) tenant_network_config: Option<TenantNetworkConfig>,
    pub(super) machine_ip: Option<Ipv4Addr>,
    pub(super) bmc_ip: Option<Ipv4Addr>,
    pub(super) ipmi_port: Option<u16>,
    pub(super) ssh_endpoint_port: Option<u16>,
    pub(super) booted_os: MaybeOsImage,
    pub(super) installed_os: OsImage,
    pub(super) state_string: Option<&'static str>,
    pub(super) tpm_identity: TpmIdentity,
    pub(super) ssh_host_key: Option<String>,
    pub(super) infiniband_port_states: HashMap<Guid, InfinibandPortState>,
    /// For a DPU machine, whether its BlueField has flipped to NIC mode. Lets the
    /// owning host observe the flip through the DPU handle and converge (detach
    /// its DPU DHCP relay). Always false for a host machine.
    pub(super) dpu_flipped_to_nic_mode: bool,
    /// Current host firmware inventory, updated on each power-on after staged
    /// firmware is applied.  Used by `persisted()` so restarts resume from the
    /// last observed versions rather than the operator-configured starting point.
    pub(super) active_host_firmware: Option<bmc_mock::HostFirmwareVersions>,
    /// Live snapshot access with startup fallback for a BMC not yet constructed.
    pub(super) bmc_persistence: crate::bmc_mock_wrapper::BmcPersistence,
    /// For a DPU machine, read-only access to its BMC's disk image and install
    /// generation. Weak, so it does not keep the BMC or its callbacks alive.
    pub(super) dpu_os_status_source: Option<bmc_mock::DpuOsStatusSource>,
}

impl Drop for MachineStateMachine {
    fn drop(&mut self) {
        if let Ok(mut state) = self.live_state.write() {
            state.tenant_network_config = None;
        }
    }
}

impl Default for LiveState {
    fn default() -> Self {
        let power_state = PowerState::On;
        LiveState {
            is_up: matches!(power_state, PowerState::On),
            power_state: PowerState::On,
            aux_power_cycle_generation: 0,
            observed_machine_id: None,
            tenant_network_config: None,
            machine_ip: None,
            bmc_ip: None,
            ipmi_port: None,
            ssh_endpoint_port: None,
            booted_os: Default::default(),
            installed_os: Default::default(),
            state_string: None,
            tpm_identity: TpmIdentity::default(),
            ssh_host_key: None,
            infiniband_port_states: HashMap::new(),
            dpu_flipped_to_nic_mode: false,
            active_host_firmware: None,
            bmc_persistence: Default::default(),
            dpu_os_status_source: None,
        }
    }
}

impl LiveState {
    /// The DPU's disk image and install generation as its BMC reports them, or
    /// `None` for a host or before the BMC starts.
    pub(super) fn dpu_os_status(&self) -> Option<bmc_mock::DpuOsStatus> {
        self.dpu_os_status_source.as_ref()?.status()
    }

    fn for_machine(
        machine_info: &MachineInfo,
        power_state: PowerState,
        tpm_identity: TpmIdentity,
    ) -> Self {
        let infiniband_port_states = match machine_info {
            MachineInfo::Host(host) => host
                .infiniband_port_guids()
                .into_iter()
                .map(|guid| {
                    let bytes: [u8; 8] = guid.into();
                    (Guid::from(bytes), InfinibandPortState::Active)
                })
                .collect(),
            MachineInfo::Dpu(_) => HashMap::new(),
        };
        Self {
            is_up: matches!(power_state, PowerState::On),
            power_state,
            tpm_identity,
            infiniband_port_states,
            ..Default::default()
        }
    }
}

pub(super) enum PersistedMachine {
    Host(PersistedDevice),
    Dpu(PersistedDpuMachine),
}

impl MachineStateMachine {
    /// Resolve the per-role [`LifecycleTimings`] for this machine from its config.
    ///
    /// Selects host or DPU timings from the [`PlatformTimingProfile`] based on
    /// `machine_info`. Called once at construction time; the result is stored on
    /// the state machine so timer arms read a single field rather than branching
    /// on `machine_info` and reaching into the config.
    fn resolve_timings(machine_info: &MachineInfo, config: &MachineConfig) -> LifecycleTimings {
        let profile = PlatformTimingProfile::for_hardware_type(&config.hw_type);
        let base = match machine_info {
            MachineInfo::Dpu(_) => profile.dpu,
            MachineInfo::Host(_) => profile.host,
        };
        let overrides_for_role = config
            .timing_overrides
            .as_ref()
            .map(|o| match machine_info {
                MachineInfo::Dpu(_) => &o.dpu,
                MachineInfo::Host(_) => &o.host,
            });
        let after_overrides = match overrides_for_role {
            Some(o) => base.with_overrides(o),
            None => base,
        };
        let resolved = after_overrides.scale(config.acceleration_factor);
        tracing::info!(
            hw_type = ?config.hw_type,
            role = match machine_info {
                MachineInfo::Dpu(_) => "dpu",
                MachineInfo::Host(_) => "host",
            },
            acceleration_factor = config.acceleration_factor,
            has_overrides = overrides_for_role.is_some(),
            reboot = ?resolved.reboot,
            power_on_os_ready = ?resolved.power_on_os_ready,
            power_off_graceful = ?resolved.power_off_graceful,
            power_off_force = ?resolved.power_off_force,
            bmc_reset = ?resolved.bmc_reset,
            firmware_upgrade = ?resolved.firmware_upgrade,
            "Resolved lifecycle timings"
        );
        resolved
    }

    pub(super) fn from_persisted(
        persisted_machine: PersistedMachine,
        machine_info: MachineInfo,
        config: Arc<MachineConfig>,
        app_context: Arc<MachineATronContext>,
        bmc_command_channel: mpsc::UnboundedSender<BmcCommand>,
        dpu_dhcp_relay: Option<DpuDhcpRelay>,
        mat_host_id: Uuid,
    ) -> MachineStateMachine {
        let (initial_os_image, tpm_identity, bmc_persistence) = match persisted_machine {
            PersistedMachine::Host(h) => (
                h.installed_os,
                TpmIdentity::Stored {
                    certificate: h.tpm_ek_certificate,
                    private_key: h.tpm_ek_private_key,
                },
                crate::bmc_mock_wrapper::BmcPersistence::from_saved(h.bmc_state),
            ),
            PersistedMachine::Dpu(d) => (
                d.installed_os,
                TpmIdentity::default(),
                crate::bmc_mock_wrapper::BmcPersistence::from_saved(d.bmc_state),
            ),
        };
        let (fsm, actions) = MachineFsm::init(true, Self::is_bmc_only(&machine_info, &config));
        let resolved_timings = Self::resolve_timings(&machine_info, &config);
        // The BMC commits its disk and task together. The MAT observation may
        // have been sampled just before that commit, so a saved BMC disk wins,
        // including an explicitly empty disk on a DPF-enabled DPU.
        let saved_disk = bmc_persistence
            .persisted()
            .and_then(|saved| saved.dpu_os_status());
        let installed_os = saved_disk
            .map(|status| OsImage::from_dpu_disk_image(status.image))
            .unwrap_or_else(|| {
                initial_installed_os(
                    matches!(machine_info, MachineInfo::Dpu(_)),
                    config.dpf_enabled,
                    initial_os_image,
                )
            });
        let mut live_state = LiveState::for_machine(&machine_info, PowerState::On, tpm_identity);
        live_state.bmc_persistence = bmc_persistence;
        MachineStateMachine {
            fsm,
            actions: actions.into_iter().collect(),
            bmc_mock: None,
            bmc_state: None,
            bmc_recovery: app_context
                .bmc_dhcp_recovery(app_context.app_config.bmc_dhcp_renewal_interval),
            bmc_injection: Arc::new(InjectionStore::new()),
            power_cycle_deadline: None,
            power_on_command: None,
            machine_on_deadline: None,
            os_ready_deadline: None,
            power_off_deadline: None,
            agent_polling_deadline: None,
            network_observation_retry_at: None,
            first_run_delay: Some(first_run_offset(config.run_interval_idle)),
            bmc_dhcp_info: None,
            machine_dhcp_info: None,
            machine_interface_id: None,
            dhcp_retry_deadline: None,
            machine_discovery_result: None,
            scout_discovery: None,
            installed_os,
            dpu_os_generation: 0,
            live_state: Arc::new(RwLock::new(live_state)),
            machine_info,
            bmc_command_channel,
            config,
            resolved_timings,
            app_context,
            dpu_dhcp_relay,
            dpu_dhcp_relay_handle: None,
            scout_stream: None,
            mat_host_id,
        }
    }

    pub(super) fn new(
        machine_info: MachineInfo,
        config: Arc<MachineConfig>,
        app_context: Arc<MachineATronContext>,
        bmc_command_channel: mpsc::UnboundedSender<BmcCommand>,
        tpm_ek_certificate: Option<EkCertificate>,
        dpu_dhcp_relay: Option<DpuDhcpRelay>,
        mat_host_id: Uuid,
    ) -> MachineStateMachine {
        let (fsm, actions) = MachineFsm::init(false, Self::is_bmc_only(&machine_info, &config));
        let resolved_timings = Self::resolve_timings(&machine_info, &config);
        let installed_os = initial_installed_os(
            matches!(machine_info, MachineInfo::Dpu(_)),
            config.dpf_enabled,
            OsImage::default(),
        );
        MachineStateMachine {
            live_state: Arc::new(RwLock::new(LiveState::for_machine(
                &machine_info,
                PowerState::Off,
                TpmIdentity::Stored {
                    certificate: tpm_ek_certificate,
                    private_key: None,
                },
            ))),
            fsm,
            actions: actions.into_iter().collect(),
            bmc_dhcp_info: None,
            bmc_mock: None,
            bmc_state: None,
            bmc_recovery: app_context
                .bmc_dhcp_recovery(app_context.app_config.bmc_dhcp_renewal_interval),
            bmc_injection: Arc::new(InjectionStore::new()),
            machine_dhcp_info: None,
            machine_interface_id: None,
            dhcp_retry_deadline: None,
            machine_discovery_result: None,
            scout_discovery: None,
            machine_on_deadline: None,
            os_ready_deadline: None,
            power_off_deadline: None,
            agent_polling_deadline: None,
            network_observation_retry_at: None,
            first_run_delay: Some(first_run_offset(config.run_interval_idle)),
            power_cycle_deadline: None,
            power_on_command: None,
            installed_os,
            dpu_os_generation: 0,
            machine_info,
            bmc_command_channel,
            config,
            resolved_timings,
            app_context,
            dpu_dhcp_relay,
            dpu_dhcp_relay_handle: None,
            scout_stream: None,
            mat_host_id,
        }
    }

    pub(super) async fn reset_bmc(
        &mut self,
        update: bmc_mock::BmcResetUpdate,
    ) -> Result<(), ActionError> {
        self.bmc_recovery.reset(update).await
    }

    pub(super) async fn advance(&mut self) -> Duration {
        if let Some(info) = self
            .bmc_recovery
            .advance(
                &self.app_context.bmc_registry,
                &self.app_context.dhcp_client,
                DhcpRequestInfo {
                    mac_address: self.machine_info.bmc_mac_address(),
                    relay_address: self.config.bmc_dhcp_relay_address,
                    vendor_class: vendor_class(&self.machine_info, DhcpRequester::Bmc),
                },
            )
            .await
        {
            self.bmc_dhcp_info = Some(info);
            self.update_live_state();
        }
        if let Some(delay) = self.first_run_delay.take() {
            return delay;
        }
        let sleep_duration = if let Some(duration) = self.process_actions().await {
            duration
        } else {
            let now = Instant::now();
            if let Some(power_cycle_deadline) = self.power_cycle_deadline
                && now > power_cycle_deadline
            {
                self.power_cycle_deadline = None;
                self.fsm_event(Event::TimerAlert(Timer::PowerCycle));
            }
            if let Some(machine_on_deadline) = self.machine_on_deadline
                && now > machine_on_deadline
            {
                self.machine_on_deadline = None;
                self.fsm_event(Event::TimerAlert(Timer::MachineOn));
            }
            if let Some(os_ready_deadline) = self.os_ready_deadline
                && now > os_ready_deadline
            {
                self.os_ready_deadline = None;
                self.fsm_event(Event::TimerAlert(Timer::OsReady));
            }
            if let Some(power_off_deadline) = self.power_off_deadline
                && now > power_off_deadline
            {
                self.power_off_deadline = None;
                self.fsm_event(Event::TimerAlert(Timer::PowerOffGraceful));
            }
            if let Some((agent_polling_deadline, timer)) = self.agent_polling_deadline
                && now > agent_polling_deadline
            {
                self.agent_polling_deadline = None;
                self.fsm_event(Event::TimerAlert(timer));
            }
            if let Some(dhcp_retry_deadline) = self.dhcp_retry_deadline
                && now > dhcp_retry_deadline
            {
                self.dhcp_retry_deadline = None;
                self.fsm_event(Event::DhcpRetryExpired);
            }

            if let Some(duration) = self.process_actions().await {
                duration
            } else {
                [
                    self.machine_on_deadline,
                    self.os_ready_deadline,
                    self.power_off_deadline,
                    self.power_cycle_deadline,
                    self.agent_polling_deadline.map(|v| v.0),
                    self.dhcp_retry_deadline,
                ]
                .iter()
                .flatten()
                .min()
                .map(|nearest| nearest.saturating_duration_since(now))
                .unwrap_or(self.config.run_interval_idle)
            }
        };
        jitter_interval(sleep_duration).min(self.bmc_recovery.next_attempt_in())
    }

    async fn process_actions(&mut self) -> Option<Duration> {
        while let Some(action) = self.actions.front() {
            self.update_live_state();
            match action {
                FsmAction::SetupBmc => match self.setup_bmc().await {
                    Ok((bmc_mock, bmc_state)) => {
                        self.bmc_mock = bmc_mock;
                        self.attach_bmc_state(bmc_state);
                        self.actions.pop_front();
                    }
                    Err(_) => return Some(self.config.run_interval_working),
                },
                FsmAction::ConsoleOutputStart => {
                    if let Some(bmc_mock) = &self.bmc_mock {
                        bmc_mock.console_output_start();
                    }
                    self.actions.pop_front();
                }
                FsmAction::ConsoleOutputStop => {
                    if let Some(bmc_mock) = &self.bmc_mock {
                        bmc_mock.console_output_stop();
                    }
                    self.actions.pop_front();
                }
                FsmAction::SetTimer(Timer::PowerCycle) => {
                    tracing::info!(
                        duration = ?self.resolved_timings.power_off_force,
                        "Timer armed: PowerCycle (power_off_force)"
                    );
                    self.power_cycle_deadline =
                        Some(Instant::now() + self.resolved_timings.power_off_force);
                    self.actions.pop_front();
                }
                FsmAction::SetTimer(Timer::MachineOn) => {
                    tracing::info!(
                        duration = ?self.resolved_timings.reboot,
                        "Timer armed: MachineOn (reboot)"
                    );
                    self.machine_on_deadline = Some(Instant::now() + self.resolved_timings.reboot);
                    self.actions.pop_front();
                }
                FsmAction::SetTimer(Timer::OsReady) => {
                    tracing::info!(
                        duration = ?self.resolved_timings.power_on_os_ready,
                        "Timer armed: OsReady (power_on_os_ready)"
                    );
                    self.os_ready_deadline =
                        Some(Instant::now() + self.resolved_timings.power_on_os_ready);
                    self.actions.pop_front();
                }
                FsmAction::SetTimer(Timer::PowerOffGraceful) => {
                    tracing::info!(
                        duration = ?self.resolved_timings.power_off_graceful,
                        "Timer armed: PowerOffGraceful (power_off_graceful)"
                    );
                    self.power_off_deadline =
                        Some(Instant::now() + self.resolved_timings.power_off_graceful);
                    self.actions.pop_front();
                }
                FsmAction::SetTimer(Timer::ScoutAgentControlPoll) => {
                    self.agent_polling_deadline = Some((
                        Instant::now() + jitter_interval(self.config.scout_run_interval),
                        Timer::ScoutAgentControlPoll,
                    ));
                    self.actions.pop_front();
                }
                FsmAction::SetTimer(Timer::DpuAgentControlPoll) => {
                    self.agent_polling_deadline = Some((
                        Instant::now() + jitter_interval(self.config.network_status_run_interval),
                        Timer::DpuAgentControlPoll,
                    ));
                    self.actions.pop_front();
                }
                FsmAction::Dhcp(DhcpType::Bmc) => match self.bmc_dhcp_discovery().await {
                    Ok(bmc_dhcp_info) => {
                        self.bmc_dhcp_info = Some(bmc_dhcp_info);
                        self.actions.pop_front();
                        self.fsm_event(Event::DhcpComplete)
                    }
                    Err(_) => {
                        self.actions.pop_front();
                        self.fsm_event(Event::dhcp_failed());
                    }
                },
                FsmAction::Dhcp(DhcpType::Machine) => match self.machine_dhcp_discovery().await {
                    Ok(machine_dhcp_info) => {
                        self.machine_interface_id = None;
                        self.machine_dhcp_info = Some(machine_dhcp_info);
                        self.actions.pop_front();
                        self.fsm_event(Event::DhcpComplete)
                    }
                    Err(_) => {
                        self.actions.pop_front();
                        self.fsm_event(Event::dhcp_failed());
                    }
                },
                FsmAction::ScheduleDhcpRetry { delay } => {
                    tracing::debug!(
                        retry_delay_milliseconds = delay.as_millis(),
                        "scheduled DHCP retry"
                    );
                    self.dhcp_retry_deadline = Some(Instant::now() + *delay);
                    self.actions.pop_front();
                }
                FsmAction::CancelDhcpRetry => {
                    self.dhcp_retry_deadline = None;
                    self.actions.pop_front();
                }
                FsmAction::PxeBootRequest => match self.pxe_boot_request().await {
                    Ok((os_image, machine_interface_id)) => {
                        self.machine_interface_id = machine_interface_id;
                        // A netbooted DPU-agent image is this simulation's stand-in
                        // for the DPF BFB install writing the OS to the DPU's disk,
                        // so record it as installed at boot. NICo's PXE serves a DPU
                        // EXIT in every DPUInit sub-state after Init; without a disk
                        // OS to fall back on, any mid-walk reboot (BIOS setup, the
                        // DPF reboot handshake, an external power-cycle) strands the
                        // DPU OS-less and dpuinit never completes. Waiting for
                        // initial discovery to succeed (which also sets this) is not
                        // enough: at cold start discovery can fail before the record
                        // exists, and the recovery reboot then EXITs into nothing.
                        if matches!(self.machine_info, MachineInfo::Dpu(_))
                            && matches!(os_image, OsImage::DpuAgent)
                        {
                            self.set_installed_os(OsImage::DpuAgent);
                        }
                        self.actions.pop_front();
                        self.fsm_event(Event::PxeComplete(os_image))
                    }
                    Err(_) => return Some(self.config.run_interval_working),
                },
                FsmAction::BmcEvent(event) => {
                    let completed_command = match event {
                        BmcEvent::PowerOn => self.power_on_command.take(),
                        BmcEvent::BootCompleted => None,
                    };
                    if let Some(bmc_state) = &self.bmc_state {
                        for effect in bmc_state.on_event(event) {
                            self.apply_bmc_event_effect(effect);
                        }
                        if let Some(command) = completed_command {
                            bmc_state.record_power_command_completed(command);
                        }
                    }
                    let dpu_power_on = matches!(event, BmcEvent::PowerOn)
                        && matches!(self.machine_info, MachineInfo::Dpu(_));
                    self.actions.pop_front();
                    if dpu_power_on {
                        // The BMC may defer committing a PowerOn until its reset
                        // callback accepts. Keep OS boot actions behind adoption.
                        self.actions.push_front(FsmAction::AdoptBmcDpuOs);
                    }
                    // A BlueField that just applied a staged NIC-mode flip on this
                    // power-on is now a plain NIC, not a managed DPU. Converge to the
                    // dormant BMC-only track: drop the queued boot actions and stop,
                    // so it no longer PXE-boots or is re-discovered as a DPU, matching
                    // a host configured `dpus_in_nic_mode` from the start.
                    let flipped_to_nic = matches!(&self.machine_info, MachineInfo::Dpu(_))
                        && self
                            .bmc_state
                            .as_ref()
                            .and_then(|bmc_state| bmc_state.bluefield_nic_mode())
                            .unwrap_or(false);
                    let already_dormant = self.fsm.is_bmc_only();
                    if flipped_to_nic && !already_dormant {
                        // Stop the converged DPU completely: drop queued boot actions
                        // and the pending timers, so `advance()` can't re-enqueue work
                        // after the FSM converges to the dormant BMC-only track.
                        self.actions.clear();
                        self.machine_on_deadline = None;
                        self.os_ready_deadline = None;
                        self.power_off_deadline = None;
                        self.power_cycle_deadline = None;
                        self.agent_polling_deadline = None;
                        // Let the FSM own the transition: it is returned by `event()`,
                        // not assigned here.
                        self.fsm_event(Event::DpuFlippedToNicMode);
                    }
                }
                FsmAction::AdoptBmcDpuOs => {
                    if self.bmc_state.as_ref().is_some_and(|state| {
                        state.update_service_state.dpu_restart_admission_pending()
                    }) {
                        return Some(self.config.run_interval_working);
                    }
                    self.adopt_bmc_dpu_os_install();
                    self.actions.pop_front();
                }
                FsmAction::InitialDiscoveryRequest(os_image) => {
                    match self.initial_discovery_request(*os_image).await {
                        Ok(None) => {
                            self.actions.pop_front();
                            self.live_state.write().unwrap().tenant_network_config = None;
                            self.fsm_event(Event::MachineNotFound)
                        }
                        Ok(Some(machine_discovery_result)) => {
                            self.set_installed_os(*os_image);
                            self.machine_discovery_result = Some(machine_discovery_result);
                            self.actions.pop_front();
                            self.fsm_event(Event::InitialDiscoveryCompleted)
                        }
                        Err(_) => return Some(self.config.discovery_retry_interval),
                    }
                }
                FsmAction::AgentControlRequest(os_image) => {
                    let os_image = *os_image;
                    match self.agent_control_request(os_image).await {
                        Ok(_) => {
                            if os_image == OsImage::Scout && self.scout_stream.is_none() {
                                let machine_id = self
                                    .machine_discovery_result
                                    .as_ref()
                                    .and_then(|result| result.machine_id)
                                    .expect("successful Scout control requires a machine ID");
                                self.scout_stream = Some(scout_stream::Handle::start(
                                    machine_id,
                                    self.app_context.app_config.carbide_api_url.clone(),
                                    self.app_context.carbide_client_config.clone(),
                                    self.app_context.app_config.scout_stream_reconnect_interval,
                                ));
                            }
                            self.actions.pop_front();
                            self.fsm_event(Event::AgentControlCompleted)
                        }
                        Err(MachineStateError::MachineNotFound(machine_id)) => {
                            tracing::warn!(%machine_id, "Machine not found during agent control, likely force deleted");
                            self.scout_discovery = None;
                            self.scout_stream = None;
                            self.actions.pop_front();
                            self.live_state.write().unwrap().tenant_network_config = None;
                            self.fsm_event(Event::MachineNotFound)
                        }
                        Err(_) => return Some(self.config.run_interval_working),
                    }
                }
                FsmAction::DpuAgentNetworkObservation => {
                    if let Some(retry_at) = self.network_observation_retry_at {
                        let remaining = retry_at.saturating_duration_since(Instant::now());
                        if !remaining.is_zero() {
                            return Some(remaining);
                        }
                        self.network_observation_retry_at = None;
                    }
                    match self.dpu_agent_network_observation().await {
                        Ok(maybe_dhcp_relay_handle) => {
                            if let Some(dhcp_relay_handle) = maybe_dhcp_relay_handle {
                                self.dpu_dhcp_relay_handle = Some(dhcp_relay_handle);
                            }
                            self.actions.pop_front();
                            self.fsm_event(Event::NetworkObservationCompleted)
                        }
                        Err(MachineStateError::MachineNotFound(machine_id)) => {
                            tracing::warn!(%machine_id, "Machine not found during network observation, likely force deleted");
                            self.actions.pop_front();
                            self.live_state.write().unwrap().tenant_network_config = None;
                            self.fsm_event(Event::MachineNotFound)
                        }
                        Err(error) => {
                            // Jitter the poll interval, not the result, so the wait
                            // never ends before the advertised pushback.
                            let Some(wait) = admission_rejection_wait(
                                &error,
                                jitter_interval(self.config.network_status_run_interval),
                            ) else {
                                return Some(self.config.run_interval_working);
                            };
                            self.network_observation_retry_at = Some(Instant::now() + wait);
                            return Some(wait);
                        }
                    }
                }
                FsmAction::CleanupOnPowerOff => {
                    self.actions.pop_front();
                    self.machine_interface_id = None;
                    self.machine_discovery_result = None;
                    self.scout_discovery = None;
                    self.dpu_dhcp_relay_handle = None;
                    self.live_state.write().unwrap().tenant_network_config = None;
                    self.scout_stream = None;
                }
            }
        }
        self.update_live_state();
        None
    }

    fn apply_bmc_event_effect(&self, effect: BmcEventEffect) {
        match effect {
            BmcEventEffect::ClearTpm => {
                if let Some(tpm) = self.host_tpm() {
                    tpm.clear();
                }
            }
        }
    }

    /// Use a newly started BMC. A DPU's BMC learns the installed image and
    /// exposes its disk status through the live state.
    fn attach_bmc_state(&mut self, bmc_state: BmcState<LiveStateCallbacks>) {
        if matches!(self.machine_info, MachineInfo::Dpu(_)) {
            self.live_state.write().unwrap().dpu_os_status_source =
                Some(bmc_state.update_service_state.dpu_os_status_source());
        }
        self.bmc_state = Some(bmc_state);
        self.set_installed_os(self.installed_os);
    }

    /// Record the OS installed on this machine. A DPU's BMC tracks the same
    /// disk, so the image is written there too.
    fn set_installed_os(&mut self, os_image: OsImage) {
        self.installed_os = os_image;
        if matches!(self.machine_info, MachineInfo::Dpu(_))
            && let Some(status) = self.bmc_state.as_ref().and_then(|bmc_state| {
                bmc_state
                    .update_service_state
                    .record_dpu_os_image(os_image.dpu_disk_image())
            })
        {
            self.dpu_os_generation = status.generation;
        }
    }

    /// Take a BFB install that the DPU's BMC applied on this power-on, so the
    /// next boot runs the new image.
    fn adopt_bmc_dpu_os_install(&mut self) {
        let Some(status) = self
            .bmc_state
            .as_ref()
            .and_then(|bmc_state| bmc_state.update_service_state.dpu_os_status())
        else {
            return;
        };
        if status.generation != self.dpu_os_generation {
            tracing::info!(image = ?status.image, generation = status.generation, "DPU booting a newly installed BFB");
            self.installed_os = OsImage::from_dpu_disk_image(status.image);
            self.dpu_os_generation = status.generation;
        }
    }

    fn fsm_event(&mut self, event: Event) {
        if matches!(
            event,
            Event::PowerCycle | Event::PowerOff | Event::PowerOffGraceful
        ) {
            abandon_machine_actions_on_power_change(
                &mut self.actions,
                self.fsm.is_bmc_initializing(),
            );

            self.machine_on_deadline = None;
            self.power_on_command = None;
            self.os_ready_deadline = None;
            self.power_off_deadline = None;
            self.power_cycle_deadline = None;
            self.agent_polling_deadline = None;
            self.network_observation_retry_at = None;
        }

        let old_state = self.fsm;
        let (new_state, actions) = self.fsm.event(event);
        tracing::info!(previous_state = ?old_state, ?event, next_state = ?new_state, ?actions, "machine FSM step");
        actions
            .into_iter()
            .for_each(|action| self.actions.push_back(action));
        self.fsm = new_state;
    }

    async fn setup_bmc(
        &mut self,
    ) -> Result<
        (
            Option<Arc<BmcMockWrapperHandle>>,
            BmcState<LiveStateCallbacks>,
        ),
        MachineStateError,
    > {
        let Some(dhcp_info) = &self.bmc_dhcp_info else {
            return Err(MachineStateError::NoBmcDhcpInfo);
        };
        self.run_bmc_mock(dhcp_info.ip_address).await
    }

    async fn bmc_dhcp_discovery(&self) -> DhcpRelayResult<DhcpResponseInfo> {
        let start = Instant::now();
        self.app_context
            .dhcp_client
            .request_ip(DhcpRequestInfo {
                mac_address: self.machine_info.bmc_mac_address(),
                relay_address: self.config.bmc_dhcp_relay_address,
                vendor_class: vendor_class(&self.machine_info, DhcpRequester::Bmc),
            })
            .await
            .inspect(|_| {
                tracing::debug!(
                    bmc_mac_address = %self.machine_info.bmc_mac_address(),
                    elapsed_milliseconds = start.elapsed().as_millis(),
                    "BMC DHCP request completed",
                );
            })
            .inspect_err(|err| {
                tracing::warn!(
                    elapsed_milliseconds = start.elapsed().as_millis(),
                    error = %err,
                    "BMC DHCP request failed",
                );
            })
    }

    async fn machine_dhcp_discovery(&self) -> Result<DhcpResponseInfo, MachineStateError> {
        let Some(primary_mac) = self.machine_info.dhcp_mac_addresses().first().copied() else {
            return Err(MachineStateError::NoMachineMacAddress);
        };

        let start = Instant::now();
        // Bound the relay wait so an unavailable DPU cannot block the host actor
        // indefinitely. Returning to the actor lets it confirm a NIC-mode flip
        // before detaching the relay, or retry the managed relay otherwise.
        const DPU_DHCP_RELAY_TIMEOUT: Duration = Duration::from_secs(10);
        let machine_dhcp_info_result = if let Some(DpuDhcpRelay::HostEnd(relay_tx)) =
            &self.dpu_dhcp_relay
        {
            tracing::debug!(primary_mac_address = %primary_mac, "requesting machine DHCP through DPU relay");
            let (reply_tx, reply_rx) = oneshot::channel();
            if relay_tx.send(reply_tx).is_err() {
                tracing::warn!(
                    primary_mac_address = %primary_mac,
                    "DPU DHCP relay request channel is closed; retrying after relay state reconciliation"
                );
                return Err(MachineStateError::DpuDhcpRelayUnavailable);
            }
            match tokio::time::timeout(DPU_DHCP_RELAY_TIMEOUT, reply_rx).await {
                // The relay answered. Preserve either its successful response or
                // the actual DHCP/API error it returned.
                Ok(Ok(result)) => result,
                Ok(Err(_)) => {
                    tracing::warn!(
                        primary_mac_address = %primary_mac,
                        "DPU DHCP relay response was canceled; retrying after relay state reconciliation"
                    );
                    return Err(MachineStateError::DpuDhcpRelayUnavailable);
                }
                Err(_) => {
                    tracing::warn!(
                        primary_mac_address = %primary_mac,
                        timeout_milliseconds = DPU_DHCP_RELAY_TIMEOUT.as_millis(),
                        "DPU DHCP relay response timed out; retrying after relay state reconciliation"
                    );
                    return Err(MachineStateError::DpuDhcpRelayUnavailable);
                }
            }
        } else {
            let direct_relay_address = direct_dhcp_relay_address(
                matches!(&self.machine_info, MachineInfo::Host(_)),
                self.config.underlay_dhcp_relay_address,
                self.config.host_inband_dhcp_relay_address,
            );
            tracing::debug!(
                primary_mac_address = %primary_mac,
                %direct_relay_address,
                "requesting machine DHCP directly"
            );
            self.app_context
                .dhcp_client
                .request_ip(DhcpRequestInfo {
                    mac_address: primary_mac,
                    relay_address: direct_relay_address,
                    vendor_class: vendor_class(&self.machine_info, DhcpRequester::System),
                })
                .await
        };
        machine_dhcp_info_result
            .inspect(|_| {
                tracing::debug!(
                    primary_mac_address = %primary_mac,
                    elapsed_milliseconds = start.elapsed().as_millis(),
                    "machine DHCP request completed"
                );
            })
            .map_err(|err| {
                tracing::debug!(
                    primary_mac_address = %primary_mac,
                    elapsed_milliseconds = start.elapsed().as_millis(),
                    error = %err,
                    "machine DHCP request failed"
                );
                err.into()
            })
    }

    async fn pxe_boot_request(
        &self,
    ) -> Result<(OsImage, Option<MachineInterfaceId>), MachineStateError> {
        let Some(dhcp_info) = self.machine_dhcp_info.as_ref() else {
            return Err(MachineStateError::NoMachineDhcpInfo);
        };

        let (architecture, product) = match self.machine_info {
            MachineInfo::Dpu(_) => (
                MachineArchitecture::Arm,
                "Machine-A-Tron Bluefield".to_string(),
            ),
            MachineInfo::Host(_) => (
                MachineArchitecture::X86,
                "Machine-A-Tron X86 Host".to_string(),
            ),
        };

        let pxe_response = send_pxe_boot_request(
            &self.app_context,
            architecture,
            dhcp_info.ip_address.into(),
            Some(product),
        )
        .await?;

        let (os, machine_interface_id) = resolve_pxe_boot(pxe_response, self.installed_os)?;

        match (&self.machine_info, os) {
            (MachineInfo::Host(_), OsImage::DpuAgent) => Err(MachineStateError::WrongOsForMachine(
                "ERROR: Running DpuAgent OS on a host machine, this should not happen.".to_string(),
            )),
            (MachineInfo::Dpu(_), OsImage::Scout) => {
                tracing::warn!("ERROR: Running Scout OS on a DPU machine, this should not happen.");
                Err(MachineStateError::WrongOsForMachine(
                    "ERROR: Running Scout OS on a DPU machine, this should not happen.".to_string(),
                ))
            }
            _ => Ok((os, machine_interface_id)),
        }
    }

    async fn initial_discovery_request(
        &self,
        os_image: OsImage,
    ) -> Result<Option<MachineDiscoveryResult>, MachineStateError> {
        if self.machine_dhcp_info.is_none() {
            return Err(MachineStateError::NoMachineDhcpInfo);
        }
        // No machine_discovery_result means we just booted. Run discovery now.
        tracing::trace!("Running initial discovery after boot");
        match self.run_machine_discovery().await {
            Ok(result) => {
                if os_image == OsImage::Scout {
                    let machine_id = result.machine_id.as_ref().ok_or(MissingMachineId)?;
                    // Inform the API that we have finished our reboot (ie. scout is now running)
                    self.app_context
                        .carbide_api_client
                        .reboot_completed(*machine_id)
                        .await?;
                }
                Ok(Some(result))
            }
            Err(MachineStateError::ClientApi(ClientApiError::InvocationError(status))) => {
                match status.code() {
                    tonic::Code::InvalidArgument => {
                        // Not ingested yet: at MAT cold start the machines power on
                        // and PXE the agent image BEFORE site-explorer has created
                        // their machine records (on real hardware NICo powers hosts
                        // on only after creation, so this window does not exist).
                        // Treat it as retryable so the queued discovery action runs
                        // again next iteration; giving up here (MachineNotFound)
                        // permanently loses the installed OS — later reboots PXE
                        // EXIT and boot OsImage::None, deadlocking dpuinit.
                        tracing::warn!(error=%status, "Machine not ingested yet; retrying discovery until site-explorer creates it.");
                        Err(MachineStateError::ClientApi(
                            ClientApiError::InvocationError(status),
                        ))
                    }
                    tonic::Code::NotFound => {
                        tracing::warn!(error=%status, "Machine not found in discovery, likely force deleted.");
                        Ok(None)
                    }
                    _ => Err(MachineStateError::ClientApi(
                        ClientApiError::InvocationError(status),
                    )),
                }
            }
            Err(
                e @ MachineStateError::ClientApi(
                    ClientApiError::Tpm(_) | ClientApiError::AttestationDenied(_),
                ),
            ) => {
                tracing::warn!(error = %e, "Host enrollment failed, retrying with a new TPM session");
                Err(e)
            }
            Err(e) => Err(e),
        }
    }

    async fn agent_control_request(&mut self, os_image: OsImage) -> Result<(), MachineStateError> {
        let machine_id = self
            .machine_discovery_result
            .as_ref()
            .and_then(|result| result.machine_id)
            .ok_or(MissingMachineId)?;

        // Ask the API server what to do next
        let start = Instant::now();
        let Some(control_response) = forge_agent_control(&self.app_context, machine_id).await
        else {
            return Err(MachineStateError::MachineNotFound(machine_id));
        };
        tracing::trace!(
            elapsed_milliseconds = start.elapsed().as_millis(),
            action = ?control_response.action,
            "forge_agent_control action received",
        );

        self.handle_agent_control_response(os_image, machine_id, &control_response)
            .await
    }

    async fn handle_agent_control_response(
        &mut self,
        os_image: OsImage,
        machine_id: MachineId,
        control_response: &ForgeAgentControlResponse,
    ) -> Result<(), MachineStateError> {
        let Some(action) = &control_response.action else {
            return Ok(());
        };
        if !matches!(
            action,
            Action::Discovery(_) | Action::Rediscovery(_) | Action::Retry(_)
        ) {
            self.scout_discovery = None;
        }
        match action {
            Action::Discovery(_) | Action::Rediscovery(_) => {
                let kind = if matches!(action, Action::Discovery(_)) {
                    ScoutDiscoveryKind::Initial
                } else {
                    ScoutDiscoveryKind::AfterFirmwareUpdate
                };
                self.complete_scout_discovery(os_image, &machine_id, kind)
                    .await?;
            }
            Action::Measure(_)
                if os_image == OsImage::Scout && self.app_context.app_config.tpm.is_some() =>
            {
                // Scout repeats enrollment for Measure. On failure the next control poll
                // checks whether the API still requests it before starting a new exchange.
                if let Err(error) = self.run_machine_discovery().await {
                    tracing::warn!(%machine_id, %error, "Host measurement requested by Scout control failed");
                }
            }
            Action::MachineValidation(_) if os_image == OsImage::Scout => {
                if let Some(validation_id) = get_validation_id(control_response) {
                    self.app_context
                        .api_client()
                        .machine_validation_complete(&machine_id, &validation_id)
                        .await?;
                }
            }
            Action::Reset(_) if os_image == OsImage::Scout => {
                tracing::debug!("Got Reset action in scout image, sending cleanup_complete");
                // Wait a bit before confirming the cleanup in order to mimic real
                // cleanup and give the tests a higher chance to observe teh cleanup state
                tokio::time::sleep(tokio::time::Duration::from_secs(2)).await;
                self.app_context
                    .api_client()
                    .cleanup_complete(&machine_id)
                    .await?;
            }
            Action::Noop(_) | Action::Retry(_) => {}
            _ => {
                tracing::warn!(
                    action = ?control_response.action,
                    os_image = %os_image,
                    "Unknown forge_agent_control action for OS image",
                );
            }
        }
        Ok(())
    }

    async fn complete_scout_discovery(
        &mut self,
        os_image: OsImage,
        machine_id: &MachineId,
        kind: ScoutDiscoveryKind,
    ) -> Result<(), MachineStateError> {
        // Core can repeat the same offer until its controller advances. After
        // registration succeeds, only the completion RPC needs to be repeated.
        if os_image == OsImage::Scout
            && matches!(self.machine_info, MachineInfo::Host(_))
            && self.app_context.app_config.tpm.is_some()
            && self.scout_discovery != Some(ScoutDiscovery::Registered(kind))
        {
            if self.scout_discovery != Some(ScoutDiscovery::Prepared(kind)) {
                self.require_host_tpm()?.clear();
                self.scout_discovery = Some(ScoutDiscovery::Prepared(kind));
            }
            self.run_machine_discovery().await?;
            self.scout_discovery = Some(ScoutDiscovery::Registered(kind));
        }
        self.send_discovery_complete(machine_id).await?;
        Ok(())
    }

    async fn dpu_agent_network_observation(
        &mut self,
    ) -> Result<Option<DpuDhcpRelayHandle>, MachineStateError> {
        let machine_id = self
            .machine_discovery_result
            .as_ref()
            .and_then(|result| result.machine_id)
            .ok_or(MissingMachineId)?;
        let network_config = match self
            .app_context
            .carbide_api_client
            .get_managed_host_network_config(DpuMachineId::try_from(machine_id)?)
            .await
        {
            Ok(config) => config,
            Err(status) if status.code() == tonic::Code::NotFound => {
                return Err(MachineStateError::MachineNotFound(machine_id));
            }
            Err(status) => return Err(status.into()),
        };

        self.live_state.write().unwrap().tenant_network_config =
            TenantNetworkConfig::from_response(machine_id, &network_config);

        // DPUs send network status periodically
        self.send_network_status_observation(machine_id.to_owned(), &network_config)
            .await?;

        // Re-spawn the host-facing DHCP relay with the freshly-fetched
        // network_config. We do this on every network observation (not
        // just the first one) because the relay captures the config it
        // was spawned with -- if we never re-spawn, the relay keeps
        // returning stale tenant IPs after an instance is released and
        // managed_host_network_config has switched back to admin-only.
        // The caller assigns the returned handle into
        // self.dpu_dhcp_relay_handle, which drops the prior handle and
        // signals the old relay task to exit.
        if let Some(DpuDhcpRelay::DpuEnd(dhcp_relay)) = self.dpu_dhcp_relay.clone() {
            Ok(Some(dhcp_relay.spawn(network_config.clone())))
        } else {
            Ok(None)
        }
    }

    pub(super) fn update_live_state(&self) {
        let mut live_state = self.live_state.write().unwrap();
        live_state.is_up = self.fsm.is_up();
        live_state.machine_ip = self.machine_ip();
        live_state.bmc_ip = self.bmc_ip();
        live_state.ipmi_port = self
            .bmc_mock
            .as_ref()
            .and_then(|bmc_mock| bmc_mock.ipmi_port());
        live_state.ssh_endpoint_port = self
            .bmc_mock
            .as_ref()
            .and_then(|bmc_mock| bmc_mock.ssh_endpoint_port());
        live_state.installed_os = self.installed_os;
        if let Some(machine_id) = self.machine_id()
            && live_state.observed_machine_id != Some(machine_id)
        {
            live_state.observed_machine_id = Some(machine_id)
        }
        live_state.state_string = Some(self.fsm.state_string());
        live_state.power_state = self.fsm.power_state();
        if let Some(bmc_state) = &self.bmc_state {
            bmc_state
                .system_state
                .set_power_state(live_state.power_state);
        }
        live_state.booted_os = self.booted_os();
        live_state.dpu_flipped_to_nic_mode = matches!(&self.machine_info, MachineInfo::Dpu(_))
            && self
                .bmc_state
                .as_ref()
                .and_then(|state| state.bluefield_nic_mode())
                .unwrap_or(false);
        live_state.active_host_firmware = self.current_host_firmware();
    }

    /// Whether this machine still relays its data-plane DHCP through a managed
    /// DPU. False once the relay is detached (see `detach_dpu_dhcp_relay`) or for
    /// a host that never had a managed DPU.
    pub(super) fn has_dpu_dhcp_relay(&self) -> bool {
        self.dpu_dhcp_relay.is_some()
    }

    /// Return the active host firmware versions from the live BMC mock inventory.
    /// Returns `None` when the BMC mock has not started yet, or when this
    /// platform has no host firmware simulation.
    pub(super) fn current_host_firmware(&self) -> Option<bmc_mock::HostFirmwareVersions> {
        let update_service = &self.bmc_state.as_ref()?.update_service_state;
        let (bmc_id, uefi_id) = update_service.host_firmware_inventory_ids()?;
        let bmc = update_service.firmware_version(bmc_id);
        let uefi = uefi_id.and_then(|id| update_service.firmware_version(id));
        if bmc.is_some() || uefi.is_some() {
            Some(bmc_mock::HostFirmwareVersions { bmc, uefi })
        } else {
            None
        }
    }

    /// Apply refreshed desired host firmware targets: update the retained
    /// `machine_info` and re-stage a running BMC mock's pending upgrades.
    pub(super) fn set_desired_host_firmware(
        &mut self,
        desired: Option<bmc_mock::HostFirmwareVersions>,
    ) {
        if let MachineInfo::Host(host) = &mut self.machine_info {
            host.desired_host_firmware = desired.clone();
        }
        let Some(bmc_state) = self.bmc_state.as_ref() else {
            return;
        };
        let update_service = &bmc_state.update_service_state;
        let Some((bmc_id, uefi_id)) = update_service.host_firmware_inventory_ids() else {
            return;
        };
        let (bmc_target, uefi_target) = match &desired {
            Some(fw) => (fw.bmc.as_deref(), fw.uefi.as_deref()),
            None => (None, None),
        };
        update_service.retarget_pending_upgrade(bmc_id, bmc_target);
        if let Some(id) = uefi_id {
            update_service.retarget_pending_upgrade(id, uefi_target);
        }
    }

    /// Stop relaying data-plane DHCP through the DPU. Once a DPU flips to NIC
    /// mode it is a plain NIC, so the host DHCPs directly on its own (former-DPU
    /// host) MAC -- the same MAC, so a retained boot interface still matches on
    /// re-ingestion. Idempotent.
    pub(super) fn detach_dpu_dhcp_relay(&mut self) {
        self.dpu_dhcp_relay = None;
        self.dpu_dhcp_relay_handle = None;
        self.live_state.write().unwrap().tenant_network_config = None;
    }

    /// Drop this host's managed DPUs from its reported inventory once they have
    /// flipped to NIC mode, so the host BMC enumerates zero managed DPUs and the
    /// host re-ingests (and rediscovers) as a zero-DPU NIC-mode machine -- the
    /// PCIe/identity signal a real flipped host would present. The flipped DPU's
    /// host-facing MAC becomes the host's own plain-NIC MAC, so the host keeps
    /// DHCPing on the same MAC and a retained boot interface still matches.
    /// No-op for a non-host machine or a host that already has no DPUs.
    pub(super) fn drop_managed_dpus(&mut self) {
        if let MachineInfo::Host(host) = &mut self.machine_info {
            if host.dpus.is_empty() {
                return;
            }
            // `non_dpu_mac_address` holds a single MAC, so this faithfully models a
            // single-DPU flip (the case this harness exercises): the former-DPU
            // host-facing MAC becomes the host's plain-NIC MAC. Preserving every NIC
            // of a multi-DPU host would need the host info to carry multiple NIC MACs
            // -- a follow-up.
            debug_assert!(
                host.dpus.len() == 1,
                "drop_managed_dpus preserves only the first former-DPU MAC; \
                 multi-DPU flip preservation is a follow-up",
            );
            if host.non_dpu_mac_address.is_none() {
                host.non_dpu_mac_address = host.dpus.first().map(|dpu| dpu.host_mac_address);
            }
            host.dpus.clear();
        }
    }

    async fn run_machine_discovery(&self) -> Result<MachineDiscoveryResult, MachineStateError> {
        let Some(machine_interface_id) = self.machine_interface_id else {
            return Err(MachineStateError::MissingInterfaceId);
        };

        let start = Instant::now();
        let (tpm, tpm_ek_certificate) = match (&self.machine_info, &self.app_context.app_config.tpm)
        {
            (MachineInfo::Host(_), Some(config)) => {
                let host_tpm = self.require_host_tpm()?;
                // Generating a fresh attestation key must not block the actor runtime.
                let measurement = config.measurement.clone();
                let boot =
                    tokio::task::spawn_blocking(move || BootTpm::new(&host_tpm, &measurement))
                        .await
                        .map_err(|err| ClientApiError::Tpm(err.into()))?
                        .map_err(ClientApiError::Tpm)?;
                (Some(boot), None)
            }
            (MachineInfo::Host(_), None) => {
                let certificate = self.live_state.read().unwrap().tpm_identity.certificate();
                (None, certificate)
            }
            (MachineInfo::Dpu(_), _) => (None, None),
        };
        let machine_discovery_result = self
            .app_context
            .api_client()
            .discover_machine(
                &self.machine_info,
                MockDiscoveryData {
                    machine_interface_id,
                    tpm_ek_certificate,
                    tpm,
                },
            )
            .await?;

        tracing::trace!(
            elapsed_milliseconds = start.elapsed().as_millis(),
            "discover_machine completed",
        );
        Ok(machine_discovery_result)
    }

    fn host_tpm(&self) -> Option<Tpm> {
        match &self.live_state.read().unwrap().tpm_identity {
            TpmIdentity::Active(tpm) => Some(tpm.clone()),
            TpmIdentity::Stored { .. } => None,
        }
    }

    fn require_host_tpm(&self) -> Result<Tpm, ClientApiError> {
        self.host_tpm().ok_or_else(|| {
            ClientApiError::Tpm(eyre::eyre!("host TPM identity was not initialized"))
        })
    }

    // Machine-a-tron receives the compatibility fields from the agent-facing response.
    #[allow(deprecated)]
    async fn send_network_status_observation(
        &self,
        machine_id: MachineId,
        network_config: &ManagedHostNetworkConfigResponse,
    ) -> Result<(), MachineStateError> {
        let mut instance_network_config_version: Option<String> = None;
        let instance_config_version: Option<String> = None;
        let mut interfaces = vec![];

        if network_config.use_admin_network {
            let iface = network_config
                .admin_interface
                .as_ref()
                .expect("use_admin_network true so admin_interface should be Some");
            let addresses = build_dual_stack_list(
                iface.ip.clone(),
                iface.ipv6_interface_config.as_ref().map(|v6| v6.ip.clone()),
            );
            let prefixes = build_dual_stack_list(
                iface.interface_prefix.clone(),
                iface
                    .ipv6_interface_config
                    .as_ref()
                    .map(|v6| v6.interface_prefix.clone()),
            );
            interfaces = vec![rpc::forge::InstanceInterfaceStatusObservation {
                function_type: iface.function_type,
                virtual_function_id: None,
                mac_address: self.machine_info.host_mac_address().map(|a| a.to_string()),
                addresses,
                prefixes,
                gateways: build_dual_stack_list(iface.gateway.clone(), None),
                network_security_group: None,
                internal_uuid: None,
            }]
        } else {
            instance_network_config_version =
                Some(network_config.instance_network_config_version.clone());

            for iface in network_config.tenant_interfaces.iter() {
                let addresses = build_dual_stack_list(
                    iface.ip.clone(),
                    iface.ipv6_interface_config.as_ref().map(|v6| v6.ip.clone()),
                );
                let prefixes = build_dual_stack_list(
                    iface.interface_prefix.clone(),
                    iface
                        .ipv6_interface_config
                        .as_ref()
                        .map(|v6| v6.interface_prefix.clone()),
                );
                interfaces.push(rpc::forge::InstanceInterfaceStatusObservation {
                    function_type: iface.function_type,
                    virtual_function_id: iface.virtual_function_id,
                    mac_address: self.machine_info.host_mac_address().map(|a| a.to_string()),
                    addresses,
                    prefixes,
                    gateways: build_dual_stack_list(iface.gateway.clone(), None),
                    network_security_group: iface.network_security_group.as_ref().map(|s| {
                        rpc::forge::NetworkSecurityGroupStatus {
                            source: s.source,
                            id: s.id.clone(),
                            version: s.version.clone(),
                        }
                    }),
                    internal_uuid: None,
                });
            }
        };

        self.app_context
            .api_client()
            .record_dpu_network_status(DpuNetworkStatusArgs {
                dpu_machine_id: DpuMachineId::try_from(machine_id)?,
                network_config_version: network_config.managed_host_config_version.clone(),
                instance_network_config_version,
                instance_config_version,
                instance_id: network_config.instance_id,
                interfaces,
                machine_config: &self.config,
            })
            .await?;
        Ok(())
    }

    pub(super) fn apply_aux_power_cycle(&mut self) -> Result<(), ActionError> {
        self.set_system_power(ResourceResetType::ForceOff)?;
        self.live_state.write().unwrap().aux_power_cycle_generation += 1;
        Ok(())
    }

    pub(super) fn set_system_power(
        &mut self,
        request: ResourceResetType,
    ) -> Result<(), ActionError> {
        use ResourceResetType::*;
        match request {
            On | ForceOn => {
                let previous_power = self.fsm.power_state();
                self.fsm_event(Event::PowerOn);
                if self.fsm.power_state() != previous_power {
                    self.power_on_command = Some(request);
                }
            }
            GracefulRestart | ForceRestart | PowerCycle | FullPowerCycle => {
                self.fsm_event(Event::PowerCycle);
                self.power_on_command = Some(request);
            }
            GracefulShutdown => self.fsm_event(Event::PowerOffGraceful),
            ForceOff => self.fsm_event(Event::PowerOff),
            PushPowerButton | Nmi | Suspend | Pause | Resume | Sleep | Hibernate
            | UnsupportedValue => {
                tracing::warn!(?request, "unsupported machine-a-tron mock power request",);
                return Err(ActionError::BadRequest(eyre::eyre!(
                    "machine-a-tron mock: unsupported power request {:?}",
                    request
                )));
            }
        };
        self.update_live_state();
        Ok(())
    }

    fn machine_id(&self) -> Option<MachineId> {
        self.machine_discovery_result
            .as_ref()
            .and_then(|result| result.machine_id)
    }

    fn machine_ip(&self) -> Option<Ipv4Addr> {
        self.machine_dhcp_info.as_ref().map(|v| v.ip_address)
    }

    fn bmc_ip(&self) -> Option<Ipv4Addr> {
        self.bmc_dhcp_info.as_ref().map(|v| v.ip_address)
    }

    pub(crate) fn bmc_injection_store(&self) -> Arc<InjectionStore> {
        self.bmc_injection.clone()
    }

    pub(super) fn booted_os(&self) -> MaybeOsImage {
        MaybeOsImage(self.fsm.booted_os())
    }

    async fn run_bmc_mock(
        &mut self,
        ip_address: Ipv4Addr,
    ) -> Result<
        (
            Option<Arc<BmcMockWrapperHandle>>,
            BmcState<LiveStateCallbacks>,
        ),
        MachineStateError,
    > {
        let bmc_mock = BmcMockWrapper::new(
            &self.machine_info,
            self.app_context.clone(),
            Arc::new(LiveStateCallbacks::new(
                self.live_state.clone(),
                self.bmc_command_channel.clone(),
            )),
            Arc::new(LiveStateHostnameQuery(self.live_state.clone())),
            self.mat_host_id,
            self.bmc_injection.clone(),
            // wires LifecycleTimings::bmc_reset (epic #3796 issue 4) and firmware_upgrade (#4494)
            Some(&self.resolved_timings),
        );

        bmc_mock
            .state()
            .system_state
            .set_power_state(self.fsm.power_state());

        let pw_override = match &self.machine_info {
            MachineInfo::Host(_) => self.app_context.app_config.host_bmc_password.as_deref(),
            MachineInfo::Dpu(_) => self.app_context.app_config.dpu_bmc_password.as_deref(),
        };
        if let Some(pw) = pw_override {
            bmc_mock
                .state()
                .account_service_state
                .change_factory_default_password(pw);
        }

        {
            let mut live_state = self.live_state.write().unwrap();
            live_state.bmc_persistence.restore(bmc_mock.state())?;
            live_state.bmc_persistence.attach(bmc_mock.state());
        }

        let maybe_bmc_mock_handle = {
            self.bmc_recovery
                .mount(
                    &self.app_context.bmc_registry,
                    ip_address,
                    bmc_mock.router().clone(),
                )
                .await;
            bmc_mock.start().await?.map(Arc::new)
        };
        if let Some(ssh_host_key) = maybe_bmc_mock_handle
            .as_ref()
            .and_then(|handle| handle.ssh_handle.as_ref())
            .map(|handle| handle.host_pubkey.clone())
        {
            self.live_state.write().unwrap().ssh_host_key = Some(ssh_host_key);
        }
        Ok((maybe_bmc_mock_handle, bmc_mock.state().clone()))
    }

    async fn send_discovery_complete(&self, machine_id: &MachineId) -> Result<(), ClientApiError> {
        let start = Instant::now();
        self.app_context
            .carbide_api_client
            .discovery_completed(*machine_id)
            .await
            .map_err(ClientApiError::InvocationError)?;
        tracing::trace!(
            elapsed_milliseconds = start.elapsed().as_millis(),
            "discovery_complete completed",
        );
        Ok(())
    }

    fn is_bmc_only(info: &MachineInfo, config: &MachineConfig) -> bool {
        match info {
            MachineInfo::Dpu(_) => config.dpus_in_nic_mode,
            MachineInfo::Host(_) => false,
        }
    }
}

impl Display for MachineStateMachine {
    fn fmt(&self, f: &mut Formatter<'_>) -> std::fmt::Result {
        self.fsm.state_string().fmt(f)
    }
}

/// Represents the image that can be booted to via PXE or installed on-device
#[derive(Debug, Clone, Copy, Default, Serialize, Deserialize, PartialEq, Eq)]
#[serde(rename_all = "snake_case")]
pub enum OsImage {
    /// Default installed OS, will sleep forever when booted to.
    #[default]
    None,
    /// This is the carbide.efi image and should only run on DPUs. It can be run via PXE or installed.
    DpuAgent,
    /// This is the scout image and can be run on hosts via PXE but should not be installed
    Scout,
    /// The vanilla pre-ingestion BFB that decommissioning installs on a DPU. It boots but runs
    /// no NICo agent.
    PreIngestionBfb,
}

impl OsImage {
    /// The BlueField disk image this installed OS corresponds to.
    fn dpu_disk_image(self) -> Option<DpuOsImage> {
        match self {
            OsImage::DpuAgent => Some(DpuOsImage::Managed),
            OsImage::PreIngestionBfb => Some(DpuOsImage::PreIngestion),
            OsImage::None | OsImage::Scout => None,
        }
    }

    /// The installed OS a BlueField disk image boots into.
    fn from_dpu_disk_image(image: Option<DpuOsImage>) -> Self {
        match image {
            Some(DpuOsImage::Managed) => OsImage::DpuAgent,
            Some(DpuOsImage::PreIngestion) => OsImage::PreIngestionBfb,
            None => OsImage::None,
        }
    }
}

impl Display for OsImage {
    fn fmt(&self, f: &mut Formatter<'_>) -> std::fmt::Result {
        match self {
            OsImage::DpuAgent => f.write_str("Dpu Agent"),
            OsImage::Scout => f.write_str("Scout"),
            OsImage::None => f.write_str("No OS"),
            OsImage::PreIngestionBfb => f.write_str("Pre-ingestion BFB"),
        }
    }
}

#[derive(Debug, Default)]
pub(super) struct MaybeOsImage(pub(super) Option<OsImage>);

impl Display for MaybeOsImage {
    fn fmt(&self, f: &mut Formatter<'_>) -> std::fmt::Result {
        match self.0 {
            None => f.write_str("<None>"),
            Some(os_image) => write!(f, "{os_image}"),
        }
    }
}

#[derive(thiserror::Error, Debug)]
pub(super) enum MachineStateError {
    #[error(
        "invalid machine state: missing interface_id for this machine in machine discovery results"
    )]
    MissingInterfaceId,
    #[error(
        "invalid machine state: missing machine_id for this machine in machine discovery results"
    )]
    MissingMachineId,
    #[error("invalid machine ID subtype: {0}")]
    InvalidMachineIdSubtype(#[from] InvalidMachineType),
    #[error("no mac addresses specified for machine")]
    NoMachineMacAddress,
    #[error("no DHCP info for BMC. this is bug")]
    NoBmcDhcpInfo,
    #[error("no DHCP info for machine. this is bug")]
    NoMachineDhcpInfo,
    #[error("error configuring listening address: {0}")]
    ListenAddressConfigError(#[from] AddressConfigError),
    #[error("error calling forge API: {0}")]
    ClientApi(#[from] ClientApiError),
    #[error("failed to get DHCP address: {0:?}")]
    DhcpError(#[from] DhcpRelayError),
    #[error("DPU DHCP relay is unavailable")]
    DpuDhcpRelayUnavailable,
    #[error("failed to get PXE response: {0}")]
    PxeError(#[from] PxeError),
    #[error("BMC mock TLS error: {0}")]
    BmcMockTls(#[from] bmc_mock::tls::Error),
    #[error("failed to restore BMC state: {0}")]
    BmcPersistence(#[from] bmc_mock::persistence::PersistenceError),
    #[error("failed to start IPMI simulator: {0}")]
    IpmiSim(#[from] bmc_mock::ipmi_sim::Error),
    #[error("mock SSH server error: {0}")]
    MockSshServer(String),
    #[error("{0}")]
    WrongOsForMachine(String),
    #[error("machine not found: {0}")]
    MachineNotFound(MachineId),
}
impl From<tonic::Status> for MachineStateError {
    fn from(err: tonic::Status) -> Self {
        MachineStateError::ClientApi(ClientApiError::InvocationError(err))
    }
}
#[derive(thiserror::Error, Debug)]
pub(super) enum AddressConfigError {
    #[error("error running ip command: {0}")]
    Io(#[from] std::io::Error),
}

#[cfg(test)]
mod tests {
    use std::sync::atomic::{AtomicUsize, Ordering};

    use bmc_mock::HostMachineInfo;
    use bmc_mock::mac_address_pool::{MacAddressPool, PoolConfig as MacAddressPoolConfig};
    use carbide_test_support::Outcome::*;
    use carbide_test_support::{Case, Check, check_cases, check_values};
    use carbide_uuid::machine::{MachineIdSource, MachineType};
    use mac_address::MacAddress;
    use rpc::admission_retry::ADMISSION_RETRY_PUSHBACK_HEADER;
    use rpc::carbide_api_client::CarbideApiClient;
    use rpc::carbide_tls_client::CarbideClientT;
    use tonic::metadata::MetadataValue;

    use super::*;

    #[tokio::test]
    async fn power_off_and_stop_clear_the_tenant_network_observation() {
        let app_context = MachineATronContext::for_test();
        let config = app_context.app_config.machines["config"].clone();
        let mac = MacAddress::new([2, 0, 0, 0, 0, 0]);
        let mut mac_pool = MacAddressPool::new_pool(MacAddressPoolConfig::new(mac, 24).unwrap());
        let host_info = HostMachineInfo::new(
            config.hw_type,
            Vec::new(),
            &mut mac_pool,
            MacAddressPoolConfig::new(mac, 24).unwrap(),
        );
        let (bmc_command_tx, _bmc_command_rx) = mpsc::unbounded_channel();
        let mut state_machine = MachineStateMachine::new(
            MachineInfo::Host(host_info),
            config.clone(),
            app_context,
            bmc_command_tx,
            None,
            None,
            Uuid::new_v4(),
        );
        let dpu_id: MachineId = "fm100dsq7h9eabr4qrfh88vipv7il5sbpfgfq6lhb30n36offacbmusfb50"
            .parse()
            .unwrap();
        let network = TenantNetworkConfig::from_response(
            dpu_id,
            &ManagedHostNetworkConfigResponse {
                is_primary_dpu: true,
                instance_id: Some("00812118-8c3e-44cb-8dc5-fd9250ddc8f8".parse().unwrap()),
                tenant_interfaces: vec![rpc::forge::FlatInterfaceConfig::default()],
                ..Default::default()
            },
        );
        let live_state = state_machine.live_state.clone();
        live_state.write().unwrap().tenant_network_config = network.clone();
        state_machine.actions = VecDeque::from([FsmAction::CleanupOnPowerOff]);

        assert!(state_machine.process_actions().await.is_none());

        assert!(live_state.read().unwrap().tenant_network_config.is_none());
        assert!(state_machine.actions.is_empty());
        live_state.write().unwrap().tenant_network_config = network;
        drop(state_machine);
        assert!(live_state.read().unwrap().tenant_network_config.is_none());
    }

    /// The BMC mock only queues a device effect. Unlike a Redfish `ForceOff`, it is
    /// not rejected for an already-off machine, since the AC cycle drops power that a
    /// controller's earlier `ForceOff` has already removed.
    #[tokio::test]
    async fn device_effect_is_queued_whatever_the_power_state() {
        let (command_tx, mut command_rx) = mpsc::unbounded_channel();
        let live_state = Arc::new(RwLock::new(LiveState::default()));
        live_state.write().unwrap().power_state = PowerState::Off;
        let callbacks = LiveStateCallbacks::new(live_state, command_tx);

        assert!(
            callbacks
                .computer_system_reset(ResourceResetType::ForceOff)
                .await
                .is_err()
        );
        callbacks
            .device_effect(DeviceEffect::AuxPowerCycle)
            .await
            .unwrap();

        assert!(matches!(
            command_rx.try_recv(),
            Ok(BmcCommand::DeviceEffect {
                effect: DeviceEffect::AuxPowerCycle,
                reply: None
            })
        ));
        assert!(command_rx.try_recv().is_err());
    }

    #[tokio::test]
    async fn first_advance_returns_the_start_offset_without_running_actions() {
        let app_context = MachineATronContext::for_test();
        let config = app_context.app_config.machines["config"].clone();
        let mac = MacAddress::new([2, 0, 0, 0, 0, 0]);
        let mut mac_pool = MacAddressPool::new_pool(MacAddressPoolConfig::new(mac, 24).unwrap());
        let host_info = HostMachineInfo::new(
            config.hw_type,
            Vec::new(),
            &mut mac_pool,
            MacAddressPoolConfig::new(mac, 24).unwrap(),
        );
        let (bmc_command_tx, _bmc_command_rx) = mpsc::unbounded_channel();
        let mut state_machine = MachineStateMachine::new(
            MachineInfo::Host(host_info),
            config.clone(),
            app_context,
            bmc_command_tx,
            None,
            None,
            Uuid::new_v4(),
        );
        let queued_actions = state_machine.actions.len();

        let offset = state_machine.advance().await;

        assert!(offset < config.run_interval_idle);
        assert!(state_machine.first_run_delay.is_none());
        assert_eq!(state_machine.actions.len(), queued_actions);
    }

    fn dpu_with_bmc(
        gate: Option<Arc<tokio::sync::Semaphore>>,
    ) -> (
        axum::Router,
        BmcState<LiveStateCallbacks>,
        MachineStateMachine,
        mpsc::UnboundedReceiver<BmcCommand>,
    ) {
        let app_context = MachineATronContext::for_test();
        let config = app_context.app_config.machines["config"].clone();
        let mac = MacAddress::new([2, 0, 0, 0, 0, 0]);
        let mut mac_pool = MacAddressPool::new_pool(MacAddressPoolConfig::new(mac, 24).unwrap());
        let dpu_info = MachineInfo::Dpu(bmc_mock::DpuMachineInfo::new(
            config.hw_type,
            &mut mac_pool,
            bmc_mock::DpuSettings::default(),
        ));
        let (bmc_command_tx, bmc_command_rx) = mpsc::unbounded_channel();
        let mut state_machine = MachineStateMachine::new(
            dpu_info.clone(),
            config,
            app_context,
            bmc_command_tx.clone(),
            None,
            None,
            Uuid::new_v4(),
        );
        // The BMC can only restart a running DPU.
        state_machine.live_state.write().unwrap().power_state = PowerState::On;
        let mut callbacks =
            LiveStateCallbacks::new(state_machine.live_state.clone(), bmc_command_tx);
        callbacks.reset_admission = gate;
        let (router, bmc_state) = bmc_mock::machine_router(
            &dpu_info,
            Arc::new(callbacks),
            "test-dpu".into(),
            false,
            bmc_mock::MachineRouterOptions {
                firmware_upgrade_duration: Some(Duration::ZERO),
                ..Default::default()
            },
        );
        state_machine.attach_bmc_state(bmc_state.clone());
        state_machine
            .live_state
            .write()
            .unwrap()
            .bmc_persistence
            .attach(&bmc_state);
        state_machine.set_installed_os(OsImage::DpuAgent);

        (router, bmc_state, state_machine, bmc_command_rx)
    }

    #[tokio::test]
    async fn power_on_completion_preserves_the_originating_command() {
        let (_, _, mut machine, _) = dpu_with_bmc(None);
        machine.fsm = MachineFsm::init(false, false)
            .0
            .event(Event::DhcpComplete)
            .0;
        machine.actions.clear();

        for command in [
            ResourceResetType::On,
            ResourceResetType::ForceRestart,
            ResourceResetType::PowerCycle,
        ] {
            machine.set_system_power(command).unwrap();
            assert!(machine.process_actions().await.is_none());
            if command != ResourceResetType::On {
                machine.fsm_event(Event::TimerAlert(Timer::PowerCycle));
                assert!(machine.process_actions().await.is_none());
            }
            assert_eq!(machine.power_on_command, Some(command));

            machine.fsm_event(Event::TimerAlert(Timer::MachineOn));
            // A redundant On must not replace the restart awaiting completion.
            machine.set_system_power(ResourceResetType::On).unwrap();
            // The original command survives until its PowerOn action is applied.
            assert_eq!(machine.power_on_command, Some(command));
            assert!(machine.process_actions().await.is_none());
            assert_eq!(machine.power_on_command, None);
        }

        machine
            .set_system_power(ResourceResetType::ForceRestart)
            .unwrap();
        assert!(machine.set_system_power(ResourceResetType::Nmi).is_err());
        assert_eq!(
            machine.power_on_command,
            Some(ResourceResetType::ForceRestart)
        );
        machine
            .set_system_power(ResourceResetType::ForceOff)
            .unwrap();
        assert_eq!(
            machine.power_on_command, None,
            "power-off cancels the restart"
        );
    }

    /// A BFB install accepted by the DPU's BMC restarts the DPU, and on that
    /// power-on the DPU takes the installed image as its OS. A later netboot of
    /// the agent image restores the managed image on the BMC.
    #[tokio::test]
    async fn dpu_boots_the_bfb_its_bmc_installed() {
        use axum::http::{Method, Request, StatusCode};
        use tower::ServiceExt;

        let (router, bmc_state, mut state_machine, mut bmc_command_rx) = dpu_with_bmc(None);

        let response = router
            .oneshot(
                Request::builder()
                    .method(Method::POST)
                    .uri("/redfish/v1/UpdateService/Actions/UpdateService.SimpleUpdate")
                    .header("Content-Type", "application/json")
                    .body(axum::body::Body::from(
                        serde_json::json!({
                            "ImageURI": "carbide-pxe.forge//public/blobs/internal/aarch64/preingestion.bfb",
                            "Targets": ["redfish/v1/UpdateService/FirmwareInventory/DPU_OS"],
                            "TransferProtocol": "HTTP",
                        })
                        .to_string(),
                    ))
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(response.status(), StatusCode::ACCEPTED);
        let task_id = response.headers()["Location"]
            .to_str()
            .unwrap()
            .rsplit('/')
            .next()
            .unwrap();
        assert_eq!(
            state_machine
                .live_state
                .read()
                .unwrap()
                .bmc_persistence
                .effect_snapshot()
                .unwrap()
                .tasks[task_id],
            bmc_mock::BmcTaskState::Running
        );
        let restart = tokio::time::timeout(Duration::from_secs(5), async {
            loop {
                match bmc_command_rx.recv().await.unwrap() {
                    BmcCommand::SetSystemPower { request, .. } => return request,
                    BmcCommand::StateRefreshIndication => {}
                    BmcCommand::DeviceEffect { .. } => {}
                }
            }
        })
        .await
        .unwrap();
        assert_eq!(restart, ResourceResetType::ForceRestart);
        assert_eq!(state_machine.installed_os, OsImage::DpuAgent);

        state_machine.actions = VecDeque::from([FsmAction::BmcEvent(BmcEvent::PowerOn)]);
        assert!(state_machine.process_actions().await.is_none());
        assert_eq!(state_machine.installed_os, OsImage::PreIngestionBfb);
        assert_eq!(
            state_machine
                .live_state
                .read()
                .unwrap()
                .bmc_persistence
                .effect_snapshot()
                .unwrap()
                .tasks[task_id],
            bmc_mock::BmcTaskState::Completed
        );
        assert_eq!(
            state_machine.live_state.read().unwrap().installed_os,
            OsImage::PreIngestionBfb
        );
        assert_eq!(
            state_machine.live_state.read().unwrap().dpu_os_status(),
            Some(bmc_mock::DpuOsStatus {
                image: Some(bmc_mock::DpuOsImage::PreIngestion),
                generation: 2
            })
        );

        // Rebuild: the agent netboot writes the managed image back, and a later
        // power-on keeps it.
        state_machine.set_installed_os(OsImage::DpuAgent);
        assert_eq!(
            bmc_state
                .update_service_state
                .dpu_os_status()
                .unwrap()
                .image,
            Some(bmc_mock::DpuOsImage::Managed)
        );
        state_machine.actions = VecDeque::from([FsmAction::BmcEvent(BmcEvent::PowerOn)]);
        assert!(state_machine.process_actions().await.is_none());
        assert_eq!(state_machine.installed_os, OsImage::DpuAgent);
    }

    #[tokio::test]
    async fn dpu_boot_waits_for_restart_admission_then_adopts_the_committed_disk() {
        use axum::http::{Request, StatusCode};
        use tower::ServiceExt;

        for rejected in [false, true] {
            let gate = Arc::new(tokio::sync::Semaphore::new(0));
            let (router, state, mut machine, mut commands) = dpu_with_bmc(Some(gate.clone()));
            let response = router
                .oneshot(
                    Request::post("/redfish/v1/UpdateService/Actions/UpdateService.SimpleUpdate")
                        .header("content-type", "application/json")
                        .body(axum::body::Body::from(
                            serde_json::json!({
                                "ImageURI": "http://bmc/preingestion.bfb",
                                "Targets": ["redfish/v1/UpdateService/FirmwareInventory/DPU_OS"],
                            })
                            .to_string(),
                        ))
                        .unwrap(),
                )
                .await
                .unwrap();
            assert_eq!(response.status(), StatusCode::ACCEPTED);
            let task = response.headers()["Location"]
                .to_str()
                .unwrap()
                .rsplit('/')
                .next()
                .unwrap();
            tokio::time::timeout(Duration::from_secs(2), async {
                loop {
                    if matches!(
                        commands.recv().await.unwrap(),
                        BmcCommand::SetSystemPower { .. }
                    ) {
                        break;
                    }
                }
            })
            .await
            .unwrap();
            assert!(state.update_service_state.dpu_restart_admission_pending());
            machine.actions = VecDeque::from([
                FsmAction::BmcEvent(BmcEvent::PowerOn),
                FsmAction::SetTimer(Timer::OsReady),
            ]);
            assert!(
                machine.process_actions().await.is_some(),
                "boot must wait for admission"
            );
            assert!(
                machine.os_ready_deadline.is_none(),
                "OS boot advanced while callback was pending"
            );
            assert_eq!(machine.installed_os, OsImage::DpuAgent);
            if rejected {
                gate.close();
            } else {
                gate.add_permits(1);
            }
            tokio::time::timeout(Duration::from_secs(2), async {
                while state.update_service_state.dpu_restart_admission_pending() {
                    tokio::task::yield_now().await;
                }
            })
            .await
            .unwrap();
            assert!(machine.process_actions().await.is_none());
            assert!(machine.os_ready_deadline.is_some());
            let expected = if rejected {
                OsImage::DpuAgent
            } else {
                OsImage::PreIngestionBfb
            };
            assert_eq!(machine.installed_os, expected);
            let boot = resolve_pxe_boot(
                PxeResponse {
                    boot_target: PxeBootTarget::Exit,
                    machine_interface_id: Some(
                        "0fd6e9a3-06fc-4a22-ad29-aca299677b00".parse().unwrap(),
                    ),
                },
                machine.installed_os,
            )
            .unwrap()
            .0;
            assert_eq!(boot, expected, "disk boot chose a stale image");
            assert_eq!(
                state.snapshot_source().effect_snapshot().unwrap().tasks[task],
                if rejected {
                    bmc_mock::BmcTaskState::Exception
                } else {
                    bmc_mock::BmcTaskState::Completed
                }
            );
            assert_eq!(
                machine.dpu_os_generation,
                state
                    .update_service_state
                    .dpu_os_status()
                    .unwrap()
                    .generation
            );
        }
    }

    #[tokio::test]
    async fn restored_dpu_disk_wins_over_a_stale_mat_os_observation() {
        for image in [None, Some(DpuOsImage::PreIngestion)] {
            let context = MachineATronContext::for_test();
            let mut config = (*context.app_config.machines["config"]).clone();
            config.dpf_enabled = true;
            let range = MacAddressPoolConfig::new(MacAddress::new([2, 0, 0, 0, 0, 0]), 24).unwrap();
            let mut pool = MacAddressPool::new_pool(range);
            let info = bmc_mock::DpuMachineInfo::new(config.hw_type, &mut pool, Default::default());
            let (_, old_bmc) = bmc_mock::machine_router(
                &MachineInfo::Dpu(info.clone()),
                Arc::new(LiveStateCallbacks::new(
                    Arc::new(RwLock::new(LiveState::default())),
                    mpsc::unbounded_channel().0,
                )),
                "dpu-snapshot".into(),
                false,
                Default::default(),
            );
            let disk = old_bmc
                .update_service_state
                .record_dpu_os_image(image)
                .unwrap();
            let saved = crate::PersistedDpuMachine {
                mat_id: Uuid::new_v4(),
                hw_type: info.hw_type,
                bmc_mac_address: info.bmc_mac_address,
                host_mac_address: info.host_mac_address,
                oob_mac_address: info.oob_mac_address,
                serial: info.serial.clone(),
                installed_os: OsImage::DpuAgent,
                dpu_index: 0,
                bmc_state: Some(old_bmc.persisted()),
                settings: info.settings.clone(),
            };
            let (sender, _receiver) = mpsc::unbounded_channel();
            let mut machine = MachineStateMachine::from_persisted(
                PersistedMachine::Dpu(saved),
                MachineInfo::Dpu(info.clone()),
                Arc::new(config),
                context,
                sender.clone(),
                None,
                Uuid::new_v4(),
            );
            assert_eq!(machine.installed_os, OsImage::from_dpu_disk_image(image));
            let (_, fresh) = bmc_mock::machine_router(
                &MachineInfo::Dpu(info),
                Arc::new(LiveStateCallbacks::new(machine.live_state.clone(), sender)),
                "restored".into(),
                false,
                Default::default(),
            );
            machine
                .live_state
                .read()
                .unwrap()
                .bmc_persistence
                .restore(&fresh)
                .unwrap();
            machine.attach_bmc_state(fresh.clone());
            machine.update_live_state();
            assert_eq!(fresh.update_service_state.dpu_os_status(), Some(disk));
            assert_eq!(
                machine.live_state.read().unwrap().installed_os,
                OsImage::from_dpu_disk_image(image)
            );
        }
    }

    fn admission_rejected(pushback: &str) -> tonic::Status {
        let mut status = tonic::Status::resource_exhausted("admission");
        status.metadata_mut().insert(
            ADMISSION_RETRY_PUSHBACK_HEADER,
            MetadataValue::try_from(pushback).unwrap(),
        );
        status
    }

    #[test]
    fn admission_rejection_wait_is_the_longer_of_pushback_and_poll_interval() {
        check_values(
            [
                Check {
                    scenario: "admission pushback shorter than the poll interval",
                    input: admission_rejected("2000"),
                    expect: Some(Duration::from_secs(5)),
                },
                Check {
                    scenario: "admission pushback longer than the poll interval",
                    input: admission_rejected("30000"),
                    expect: Some(Duration::from_secs(30)),
                },
                Check {
                    scenario: "failure other than an admission rejection",
                    input: tonic::Status::unavailable("connection refused"),
                    expect: None,
                },
            ],
            |status| {
                admission_rejection_wait(&MachineStateError::from(status), Duration::from_secs(5))
            },
        );
    }

    /// Connection provider for an API that rejects every call for admission
    /// and counts the calls.
    #[derive(Debug)]
    struct AdmissionRejectingApi(Arc<AtomicUsize>);

    #[async_trait::async_trait]
    impl tonic_client_wrapper::ConnectionProvider<CarbideClientT> for AdmissionRejectingApi {
        async fn provide_connection(&self) -> Result<CarbideClientT, tonic::Status> {
            self.0.fetch_add(1, Ordering::SeqCst);
            Err(admission_rejected("2000"))
        }

        async fn connection_is_stale(&self, _: std::time::SystemTime) -> bool {
            false
        }

        fn connection_url(&self) -> &str {
            "https://api.test"
        }
    }

    fn test_tpm_config() -> crate::TpmConfig {
        crate::TpmConfig {
            ca_key_path: None,
            measurement: "firmware1".into(),
        }
    }

    fn test_tpm_host(
        app_context: Arc<MachineATronContext>,
        ca: Option<&tpm_mock::LabCa>,
    ) -> MachineStateMachine {
        let config = app_context.app_config.machines["config"].clone();
        let mac = MacAddress::new([2, 0, 0, 0, 0, 0]);
        let pool_config = MacAddressPoolConfig::new(mac, 24).unwrap();
        let mut mac_pool = MacAddressPool::new_pool(pool_config);
        let host = HostMachineInfo::new(config.hw_type, Vec::new(), &mut mac_pool, pool_config);
        let host_id = host.bmc_mac_address.to_string();
        let (bmc_command_tx, _bmc_command_rx) = mpsc::unbounded_channel();
        let machine = MachineStateMachine::new(
            MachineInfo::Host(host),
            config,
            app_context,
            bmc_command_tx,
            Some(vec![1].into()),
            None,
            Uuid::new_v4(),
        );
        if let Some(ca) = ca {
            machine
                .live_state
                .write()
                .unwrap()
                .tpm_identity
                .initialize(ca, &host_id)
                .unwrap();
        }
        machine
    }

    fn attestation_key_was_cleared(attestation: &mut tpm_mock::AttestationContext) -> bool {
        // The mock rejects a cleared key before decoding the challenge.
        matches!(
            attestation.activate(&[], &[]),
            Err(tpm_mock::Error::AttestationKeyCleared)
        )
    }

    #[tokio::test(start_paused = true)]
    async fn scout_measure_and_cleanup_do_not_clear_tpm() {
        let ca = tpm_mock::LabCa::generate().unwrap();
        let machine_id = MachineId::new(MachineIdSource::Tpm, [0; 32], MachineType::Host);

        for (simulate_tpm, expected_attempts) in [(false, 0), (true, 1)] {
            let calls = Arc::new(AtomicUsize::new(0));
            let mut app_context = MachineATronContext::for_test();
            let context = Arc::get_mut(&mut app_context).unwrap();
            context.app_config.tpm = simulate_tpm.then(test_tpm_config);
            context.carbide_api_client = CarbideApiClient::build(
                AdmissionRejectingApi(calls.clone()),
                carbide_instrument::Instrumentation::noop(),
            );
            let mut machine = test_tpm_host(app_context, simulate_tpm.then_some(&ca));
            machine.machine_interface_id = Some(MachineInterfaceId::new());
            let mut old_attestation = simulate_tpm.then(|| {
                machine
                    .host_tpm()
                    .unwrap()
                    .begin_attestation("firmware1", 12)
                    .unwrap()
            });

            // Admission failure must return control to the poll loop after one attempt.
            machine
                .handle_agent_control_response(
                    OsImage::Scout,
                    machine_id,
                    &ForgeAgentControlResponse::measure(),
                )
                .await
                .unwrap();
            assert_eq!(calls.load(Ordering::SeqCst), expected_attempts);
            if let Some(attestation) = &mut old_attestation {
                assert!(!attestation_key_was_cleared(attestation));
            }

            let result = machine
                .handle_agent_control_response(
                    OsImage::Scout,
                    machine_id,
                    &ForgeAgentControlResponse::reset(),
                )
                .await;
            assert!(result.is_err());
            assert_eq!(calls.load(Ordering::SeqCst), expected_attempts + 1);
            if let Some(attestation) = &mut old_attestation {
                assert!(!attestation_key_was_cleared(attestation));
            }
        }
    }

    #[derive(Debug)]
    struct InProcessDiscoveryApi(std::sync::Mutex<CarbideClientT>);

    #[async_trait::async_trait]
    impl tonic_client_wrapper::ConnectionProvider<CarbideClientT> for InProcessDiscoveryApi {
        async fn provide_connection(&self) -> Result<CarbideClientT, tonic::Status> {
            Ok(self.0.lock().unwrap().clone())
        }

        async fn connection_is_stale(&self, _: std::time::SystemTime) -> bool {
            false
        }

        fn connection_url(&self) -> &str {
            "https://api.test"
        }
    }

    #[tokio::test]
    async fn scout_discovery_clears_once_across_retries_and_duplicate_offers() {
        use rpc::carbide_tls_client::TransportError;
        use rpc::forge::MachineDiscoveryCompletedResponse;
        use tonic::body::Body;
        use tower::ServiceExt;

        use crate::api_client::grpc_response;

        let ca = tpm_mock::LabCa::generate().unwrap();
        let machine_id = MachineId::new(MachineIdSource::Tpm, [0; 32], MachineType::Host);
        let mut app_context = MachineATronContext::for_test();
        let replies = Arc::new(std::sync::Mutex::new(VecDeque::<(
            &str,
            hyper::Response<Body>,
        )>::new()));
        let pending = replies.clone();
        let transport = tower::service_fn(move |request: hyper::Request<Body>| {
            let (path, response) = pending
                .lock()
                .unwrap()
                .pop_front()
                .expect("expected an RPC");
            assert_eq!(request.uri().path(), path);
            std::future::ready(Ok::<_, TransportError>(response))
        });
        let context = Arc::get_mut(&mut app_context).unwrap();
        context.app_config.tpm = Some(test_tpm_config());
        context.carbide_api_client = CarbideApiClient::build(
            InProcessDiscoveryApi(std::sync::Mutex::new(CarbideClientT::new(
                transport.boxed_clone(),
            ))),
            carbide_instrument::Instrumentation::noop(),
        );
        let mut machine = test_tpm_host(app_context, Some(&ca));
        machine.machine_interface_id = Some(MachineInterfaceId::new());
        let host_tpm = machine.host_tpm().unwrap();
        let discover_machine = rpc::service_path!("DiscoverMachine");
        let discovery_completed = rpc::service_path!("DiscoveryCompleted");
        let registration = MachineDiscoveryResult {
            machine_id: Some(machine_id),
            machine_certificate: Some(Default::default()),
            ..Default::default()
        };
        let unavailable = || tonic::Status::unavailable("try again").into_http::<Body>();
        let acknowledged = || grpc_response(MachineDiscoveryCompletedResponse {}).map(Body::new);

        for response in [
            ForgeAgentControlResponse::discovery(),
            ForgeAgentControlResponse {
                action: Some(Action::Rediscovery(
                    rpc::forge_agent_control_response::Discovery {},
                )),
                ..Default::default()
            },
        ] {
            replies.lock().unwrap().extend([
                (discover_machine, unavailable()),
                (
                    discover_machine,
                    grpc_response(registration.clone()).map(Body::new),
                ),
                (discovery_completed, unavailable()),
                (discovery_completed, acknowledged()),
                (discovery_completed, acknowledged()),
            ]);
            let mut old_attestation = host_tpm.begin_attestation("firmware1", 12).unwrap();
            assert!(matches!(
                machine
                    .handle_agent_control_response(OsImage::Scout, machine_id, &response)
                    .await,
                Err(MachineStateError::ClientApi(ClientApiError::InvocationError(status)))
                    if status.code() == tonic::Code::Unavailable
            ));
            assert!(attestation_key_was_cleared(&mut old_attestation));

            let mut prepared_attestation = host_tpm.begin_attestation("firmware1", 12).unwrap();
            for poll in [
                ForgeAgentControlResponse::default(),
                ForgeAgentControlResponse::retry(),
            ] {
                machine
                    .handle_agent_control_response(OsImage::Scout, machine_id, &poll)
                    .await
                    .unwrap();
            }
            assert!(matches!(
                machine
                    .handle_agent_control_response(OsImage::Scout, machine_id, &response)
                    .await,
                Err(MachineStateError::ClientApi(ClientApiError::InvocationError(status)))
                    if status.code() == tonic::Code::Unavailable
            ));
            assert!(!attestation_key_was_cleared(&mut prepared_attestation));
            for _ in 0..2 {
                machine
                    .handle_agent_control_response(OsImage::Scout, machine_id, &response)
                    .await
                    .unwrap();
                assert!(!attestation_key_was_cleared(&mut prepared_attestation));
            }
            assert!(replies.lock().unwrap().is_empty());
        }
    }

    #[tokio::test]
    async fn staged_dell_tpm_clear_applies_at_next_host_boot() {
        use axum::body::Body;
        use axum::http::{Method, Request, StatusCode};
        use tower::ServiceExt;

        let ca = tpm_mock::LabCa::generate().unwrap();
        for simulate_tpm in [false, true] {
            let mut app_context = MachineATronContext::for_test();
            Arc::get_mut(&mut app_context).unwrap().app_config.tpm =
                simulate_tpm.then(test_tpm_config);
            let mut machine = test_tpm_host(app_context, simulate_tpm.then_some(&ca));
            let host_tpm = simulate_tpm.then(|| machine.host_tpm().unwrap());
            let mut old_attestation = host_tpm
                .as_ref()
                .map(|tpm| tpm.begin_attestation("firmware1", 12).unwrap());
            let certificate = machine
                .live_state
                .read()
                .unwrap()
                .tpm_identity
                .certificate();
            let callbacks = LiveStateCallbacks::new(
                machine.live_state.clone(),
                machine.bmc_command_channel.clone(),
            );
            let (router, bmc_state) = bmc_mock::machine_router(
                &machine.machine_info,
                Arc::new(callbacks),
                "test-host".into(),
                false,
                Default::default(),
            );
            machine.attach_bmc_state(bmc_state);
            machine.set_installed_os(OsImage::Scout);
            machine.fsm = MachineFsm::init(true, false).0.event(Event::DhcpComplete).0;
            machine.actions.clear();
            machine.fsm_event(Event::TimerAlert(Timer::MachineOn));
            assert!(machine.process_actions().await.is_none());

            let response = router
                .oneshot(
                    Request::builder()
                        .method(Method::PATCH)
                        .uri("/redfish/v1/Systems/System.Embedded.1/Bios/Settings")
                        .header("Content-Type", "application/json")
                        .body(Body::from(r#"{"Attributes":{"Tpm2Hierarchy":"Clear"}}"#))
                        .unwrap(),
                )
                .await
                .unwrap();
            assert_eq!(response.status(), StatusCode::OK);

            for reboot in 0..2 {
                machine
                    .set_system_power(ResourceResetType::ForceRestart)
                    .unwrap();
                assert!(machine.process_actions().await.is_none());
                machine.fsm_event(Event::TimerAlert(Timer::PowerCycle));
                assert!(machine.process_actions().await.is_none());
                if let Some(attestation) = &mut old_attestation {
                    assert!(!attestation_key_was_cleared(attestation));
                }

                machine.fsm_event(Event::TimerAlert(Timer::MachineOn));
                assert!(machine.process_actions().await.is_none());
                assert_eq!(machine.installed_os, OsImage::Scout);
                assert_eq!(
                    machine
                        .live_state
                        .read()
                        .unwrap()
                        .tpm_identity
                        .certificate(),
                    certificate
                );
                if let Some(attestation) = &mut old_attestation {
                    assert_eq!(attestation_key_was_cleared(attestation), reboot == 0);
                }
                old_attestation = host_tpm
                    .as_ref()
                    .map(|tpm| tpm.begin_attestation("firmware1", 12).unwrap());
            }
        }
    }

    #[tokio::test(start_paused = true)]
    async fn rejected_network_observation_is_not_sent_again_before_its_wait_ends() {
        let calls = Arc::new(AtomicUsize::new(0));
        let mut app_context = MachineATronContext::for_test();
        let context = Arc::get_mut(&mut app_context).expect("a new test context is not shared");
        context.carbide_api_client = CarbideApiClient::build(
            AdmissionRejectingApi(calls.clone()),
            carbide_instrument::Instrumentation::noop(),
        );
        let config = app_context.app_config.machines["config"].clone();
        let mac = MacAddress::new([2, 0, 0, 0, 0, 0]);
        let mut mac_pool = MacAddressPool::new_pool(MacAddressPoolConfig::new(mac, 24).unwrap());
        let dpu_info = bmc_mock::DpuMachineInfo::new(
            config.hw_type,
            &mut mac_pool,
            bmc_mock::DpuSettings::default(),
        );
        let (bmc_command_tx, _bmc_command_rx) = mpsc::unbounded_channel();
        let mut machine = MachineStateMachine::new(
            MachineInfo::Dpu(dpu_info),
            config,
            app_context,
            bmc_command_tx,
            None,
            None,
            Uuid::new_v4(),
        );
        let dpu_id: MachineId = "fm100dsq7h9eabr4qrfh88vipv7il5sbpfgfq6lhb30n36offacbmusfb50"
            .parse()
            .unwrap();
        machine.machine_discovery_result = Some(MachineDiscoveryResult {
            machine_id: Some(dpu_id),
            ..Default::default()
        });
        machine.actions = VecDeque::from([FsmAction::DpuAgentNetworkObservation]);

        // The test config polls every 5 s, jittered by up to 10 percent, and
        // the advertised pushback is 2 s.
        let wait = machine
            .process_actions()
            .await
            .expect("a rejected observation waits");
        assert!(
            (Duration::from_millis(4500)..=Duration::from_millis(5500)).contains(&wait),
            "{wait:?}"
        );
        assert_eq!(calls.load(Ordering::SeqCst), 1);

        // A wake-up before the wait ends sends nothing.
        tokio::time::advance(wait - Duration::from_millis(1)).await;
        assert_eq!(
            machine.process_actions().await,
            Some(Duration::from_millis(1))
        );
        assert_eq!(calls.load(Ordering::SeqCst), 1);

        // The observation stayed queued and is sent again once the wait ends.
        tokio::time::advance(Duration::from_millis(1)).await;
        assert!(machine.process_actions().await.is_some());
        assert_eq!(calls.load(Ordering::SeqCst), 2);
        assert!(matches!(
            machine.actions.front(),
            Some(FsmAction::DpuAgentNetworkObservation)
        ));

        // A power change drops the wait.
        machine
            .set_system_power(ResourceResetType::ForceOff)
            .unwrap();
        assert!(machine.network_observation_retry_at.is_none());
    }

    #[test]
    fn resolves_pxe_boot_identity_requirements() {
        let machine_interface_id: MachineInterfaceId =
            "0fd6e9a3-06fc-4a22-ad29-aca299677b00".parse().unwrap();

        check_cases(
            [
                Case {
                    scenario: "Scout netboot",
                    input: (
                        PxeResponse {
                            boot_target: PxeBootTarget::Scout,
                            machine_interface_id: Some(machine_interface_id),
                        },
                        OsImage::None,
                    ),
                    expect: Yields((OsImage::Scout, Some(machine_interface_id))),
                },
                Case {
                    scenario: "DPU agent netboot",
                    input: (
                        PxeResponse {
                            boot_target: PxeBootTarget::DpuAgent,
                            machine_interface_id: Some(machine_interface_id),
                        },
                        OsImage::None,
                    ),
                    expect: Yields((OsImage::DpuAgent, Some(machine_interface_id))),
                },
                Case {
                    scenario: "exit to installed Scout",
                    input: (
                        PxeResponse {
                            boot_target: PxeBootTarget::Exit,
                            machine_interface_id: Some(machine_interface_id),
                        },
                        OsImage::Scout,
                    ),
                    expect: Yields((OsImage::Scout, Some(machine_interface_id))),
                },
                Case {
                    scenario: "unknown machine exits without an installed OS",
                    input: (
                        PxeResponse {
                            boot_target: PxeBootTarget::Exit,
                            machine_interface_id: None,
                        },
                        OsImage::None,
                    ),
                    expect: Yields((OsImage::None, None)),
                },
                Case {
                    scenario: "Scout netboot without an interface ID",
                    input: (
                        PxeResponse {
                            boot_target: PxeBootTarget::Scout,
                            machine_interface_id: None,
                        },
                        OsImage::None,
                    ),
                    expect: Fails,
                },
                Case {
                    scenario: "exit to installed Scout without an interface ID",
                    input: (
                        PxeResponse {
                            boot_target: PxeBootTarget::Exit,
                            machine_interface_id: None,
                        },
                        OsImage::Scout,
                    ),
                    expect: Fails,
                },
            ],
            |(pxe_response, installed_os)| {
                resolve_pxe_boot(pxe_response, installed_os).map_err(drop)
            },
        );
    }

    #[test]
    fn direct_dhcp_relay_selection() {
        let underlay = Ipv4Addr::new(172, 21, 0, 1);
        let host_inband = Ipv4Addr::new(172, 22, 0, 1);

        check_values(
            [
                Check {
                    scenario: "NIC-mode or zero-DPU host",
                    input: (true, Some(host_inband)),
                    expect: host_inband,
                },
                Check {
                    scenario: "legacy host without HostInband configuration",
                    input: (true, None),
                    expect: underlay,
                },
                Check {
                    scenario: "DPU ignores HostInband configuration",
                    input: (false, Some(host_inband)),
                    expect: underlay,
                },
            ],
            |(is_host, host_inband)| direct_dhcp_relay_address(is_host, underlay, host_inband),
        );
    }

    #[test]
    fn dpf_managed_dpus_start_with_installed_dpu_agent() {
        check_values(
            [
                Check {
                    scenario: "new DPU of a DPF-enabled host",
                    input: (true, true, OsImage::None),
                    expect: OsImage::DpuAgent,
                },
                Check {
                    scenario: "new DPU of a host without DPF",
                    input: (true, false, OsImage::None),
                    expect: OsImage::None,
                },
                Check {
                    scenario: "new host under DPF",
                    input: (false, true, OsImage::None),
                    expect: OsImage::None,
                },
                Check {
                    scenario: "restored DPF DPU keeps a recorded Scout",
                    input: (true, true, OsImage::Scout),
                    expect: OsImage::Scout,
                },
                Check {
                    scenario: "restored host keeps a recorded Scout",
                    input: (false, true, OsImage::Scout),
                    expect: OsImage::Scout,
                },
            ],
            |(is_dpu, dpf_enabled, recorded)| initial_installed_os(is_dpu, dpf_enabled, recorded),
        );
    }

    #[test]
    fn power_change_abandons_queued_machine_actions() {
        let queued = |actions: &[FsmAction]| VecDeque::from(actions.to_vec());

        check_values(
            [
                Check {
                    scenario: "failing machine DHCP no longer blocks power-off cleanup",
                    input: (queued(&[FsmAction::Dhcp(DhcpType::Machine)]), false),
                    expect: vec![],
                },
                Check {
                    scenario: "in-band work from the previous boot is abandoned",
                    input: (
                        queued(&[
                            FsmAction::SetupBmc,
                            FsmAction::ConsoleOutputStart,
                            FsmAction::Dhcp(DhcpType::Machine),
                            FsmAction::SetTimer(Timer::PowerCycle),
                            FsmAction::SetTimer(Timer::MachineOn),
                            FsmAction::SetTimer(Timer::OsReady),
                            FsmAction::SetTimer(Timer::PowerOffGraceful),
                            FsmAction::SetTimer(Timer::ScoutAgentControlPoll),
                            FsmAction::SetTimer(Timer::DpuAgentControlPoll),
                            FsmAction::PxeBootRequest,
                            FsmAction::InitialDiscoveryRequest(OsImage::Scout),
                            FsmAction::AgentControlRequest(OsImage::Scout),
                            FsmAction::DpuAgentNetworkObservation,
                            FsmAction::BmcEvent(BmcEvent::PowerOn),
                            FsmAction::BmcEvent(BmcEvent::BootCompleted),
                            FsmAction::AdoptBmcDpuOs,
                            FsmAction::ConsoleOutputStop,
                            FsmAction::CleanupOnPowerOff,
                        ]),
                        false,
                    ),
                    expect: vec![
                        format!("{:?}", FsmAction::SetupBmc),
                        format!("{:?}", FsmAction::ConsoleOutputStop),
                        format!("{:?}", FsmAction::CleanupOnPowerOff),
                    ],
                },
                Check {
                    scenario: "out-of-band BMC DHCP stays queued across a power change",
                    input: (queued(&[FsmAction::Dhcp(DhcpType::Bmc)]), true),
                    expect: vec![format!("{:?}", FsmAction::Dhcp(DhcpType::Bmc))],
                },
                Check {
                    scenario: "BMC retry work stays queued during BMC initialization",
                    input: (
                        queued(&[
                            FsmAction::ScheduleDhcpRetry {
                                delay: Duration::from_secs(4),
                            },
                            FsmAction::CancelDhcpRetry,
                        ]),
                        true,
                    ),
                    expect: vec![
                        format!(
                            "{:?}",
                            FsmAction::ScheduleDhcpRetry {
                                delay: Duration::from_secs(4),
                            }
                        ),
                        format!("{:?}", FsmAction::CancelDhcpRetry),
                    ],
                },
                Check {
                    scenario: "machine retry work is abandoned after BMC initialization",
                    input: (
                        queued(&[
                            FsmAction::ScheduleDhcpRetry {
                                delay: Duration::from_secs(4),
                            },
                            FsmAction::CancelDhcpRetry,
                        ]),
                        false,
                    ),
                    expect: vec![],
                },
                Check {
                    scenario: "power change without queued in-band work changes nothing",
                    input: (
                        queued(&[FsmAction::SetupBmc, FsmAction::CleanupOnPowerOff]),
                        false,
                    ),
                    expect: vec![
                        format!("{:?}", FsmAction::SetupBmc),
                        format!("{:?}", FsmAction::CleanupOnPowerOff),
                    ],
                },
            ],
            |(mut actions, preserve_dhcp_retry)| {
                abandon_machine_actions_on_power_change(&mut actions, preserve_dhcp_retry);
                actions.iter().map(|action| format!("{action:?}")).collect()
            },
        );
    }
}
