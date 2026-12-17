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
use std::collections::VecDeque;
use std::net::Ipv4Addr;
use std::sync::{Arc, Mutex, RwLock};
use std::time::Duration;

use axum::Router;
use bmc_mock::actor::{Actor, ActorCallbacks, ActorMailbox, ActorResult, AlarmId};
use bmc_mock::injection::InjectionStore;
use bmc_mock::mac_address_pool::{MacAddressPool, PoolConfig as MacAddressPoolConfig};
use bmc_mock::{
    ActionError, Callbacks, DeviceEffect, HostMachineInfo, HostnameQuerying, MachineInfo,
    NvueState, POWER_CYCLE_DELAY, ResourceResetType,
};
#[cfg(test)]
use eyre::WrapErr;
use nv_redfish::schema::resource::PowerState;
use tokio::task::JoinHandle;
// The actor executor waits on Tokio time; create its alarm deadlines on that clock too.
use tokio::time::Instant;
use uuid::Uuid;

use crate::bmc_mock_wrapper::{BmcCommand, BmcDhcpRecovery, BmcMockWrapper, BmcMockWrapperHandle};
use crate::config::{self, MachineATronContext, MachineConfig, PersistedDevice};
use crate::dhcp_wrapper::{DhcpRequestInfo, DhcpRequester, DhcpResponseInfo, vendor_class};
use crate::machine_state_machine::{MachineStateError, OsImage};
use crate::run_jitter::{first_run_offset, jitter_interval};
use crate::saturating_add_duration_to_instant;
use crate::status::{BmcStatus, DeviceKind, DeviceStatus, DeviceStatusConfig, EndpointStatus};
use crate::switch_fsm::{Action, DhcpEndpoint, Event, SwitchFsm, Timer};

fn abandon_nvos_dhcp_on_power_change(actions: &mut VecDeque<Action>) {
    actions.retain(|action| !matches!(action, Action::Dhcp(DhcpEndpoint::Nvos)));
}

#[derive(Debug)]
struct SwitchLiveState {
    power_state: PowerState,
    reboot_generation: u64,
    bmc_ip: Option<Ipv4Addr>,
    nvos_ip: Option<Ipv4Addr>,
    ipmi_port: Option<u16>,
    ssh_endpoint_port: Option<u16>,
    ssh_host_key: Option<String>,
    state: &'static str,
    bmc_persistence: crate::bmc_mock_wrapper::BmcPersistence,
}

impl SwitchLiveState {
    fn new(fsm: &SwitchFsm) -> Self {
        Self {
            power_state: fsm.power_state(),
            reboot_generation: 0,
            bmc_ip: None,
            nvos_ip: None,
            ipmi_port: None,
            ssh_endpoint_port: None,
            ssh_host_key: None,
            state: fsm.state_string(),
            bmc_persistence: Default::default(),
        }
    }
}

#[derive(Debug, Clone)]
struct SwitchCallbacks {
    state: Arc<RwLock<SwitchLiveState>>,
    mailbox: ActorMailbox<SwitchMessage>,
}

impl SwitchCallbacks {
    pub(crate) fn set_power_state(&self, reset_type: ResourceResetType) -> Result<(), ActionError> {
        bmc_mock::validate_power_reset(self.state.read().unwrap().power_state, reset_type)?;
        self.mailbox
            .send(SwitchMessage::Bmc(BmcCommand::SetSystemPower {
                request: reset_type,
                reply: None,
            }))
            .map_err(|error| ActionError::Internal(error.into()))
    }
}

impl Callbacks for SwitchCallbacks {
    async fn computer_system_reset(
        &self,
        reset_type: ResourceResetType,
    ) -> Result<(), ActionError> {
        self.set_power_state(reset_type)
    }

    async fn device_effect(&self, effect: DeviceEffect) -> Result<(), ActionError> {
        if !matches!(&effect, DeviceEffect::ResetBmcToDefaults(_)) {
            return Err(ActionError::BadRequest(eyre::eyre!(
                "unsupported device effect"
            )));
        }
        let (reply, response) = tokio::sync::oneshot::channel();
        self.mailbox
            .send(SwitchMessage::Bmc(BmcCommand::DeviceEffect {
                effect,
                reply: Some(reply),
            }))
            .map_err(|error| ActionError::Internal(error.into()))?;
        response
            .await
            .map_err(|error| ActionError::Internal(error.into()))?
    }

    fn state_refresh_indication(&self) {
        self.mailbox
            .send(SwitchMessage::Bmc(BmcCommand::StateRefreshIndication))
            .ok();
    }
}

#[derive(Debug)]
struct SwitchHostname;

impl HostnameQuerying for SwitchHostname {
    fn get_hostname(&'_ self) -> Cow<'_, str> {
        Cow::Borrowed("localhost")
    }
}

pub(crate) struct SwitchActor {
    mat_id: Uuid,
    machine_config_section: String,
    host_info: HostMachineInfo,
    app_context: Arc<MachineATronContext>,
    config: Arc<MachineConfig>,
    live_state: Arc<RwLock<SwitchLiveState>>,
    bmc_injection: Arc<InjectionStore>,
    /// The switch's NVOS: its NVUE REST API, mounted at the NVOS lease while
    /// NVOS runs, and the state NICo's password rotation reaches. `None` for
    /// a hardware profile without one, which only tests configure.
    nvos: Option<Nvos>,
    nvos_route_owner: Uuid,
    _bmc_mock: Option<Arc<BmcMockWrapperHandle>>,
    bmc_state: Option<bmc_mock::BmcState<SwitchCallbacks>>,
    bmc_dhcp_info: Option<DhcpResponseInfo>,
    bmc_recovery: BmcDhcpRecovery,
    fsm: SwitchFsm,
    actions: VecDeque<Action>,
    /// Spreads a fleet that starts together over the idle interval.
    first_run_delay: Option<Duration>,
    run_alarm: Option<AlarmId>,
    power_cycle_alarm: Option<AlarmId>,
    dhcp_retry_alarm: Option<AlarmId>,
}

/// A simulated switch's NVOS, as bmc-mock serves it.
#[derive(Clone, Debug)]
struct Nvos {
    router: Router,
    state: Arc<NvueState>,
}

impl Nvos {
    /// The NVOS of `host_info`, sharing the switch's fault-injection rules,
    /// when its hardware profile has one.
    fn for_switch(host_info: &HostMachineInfo, injection: Arc<InjectionStore>) -> Option<Self> {
        let (router, state) = bmc_mock::nvue_router(host_info, injection)?;
        Some(Self { router, state })
    }
}

impl SwitchActor {
    pub(crate) fn new(
        app_context: Arc<MachineATronContext>,
        machine_config_section: String,
        config: Arc<MachineConfig>,
        mac_pool: &mut MacAddressPool,
        hw_mac_addr_pool: MacAddressPoolConfig,
    ) -> Self {
        // Simulated switches start powered so NVOS can boot and expose its management interface.
        let (fsm, actions) = SwitchFsm::init(true);
        let first_run_delay = Some(first_run_offset(config.run_interval_idle));
        let host_info = HostMachineInfo {
            rack_placement: config.rack_placement,
            ..HostMachineInfo::new(config.hw_type, Vec::new(), mac_pool, hw_mac_addr_pool)
        };
        let bmc_injection = Arc::new(InjectionStore::new());
        let bmc_recovery = app_context.bmc_dhcp_recovery(Duration::ZERO);
        Self {
            mat_id: Uuid::new_v4(),
            machine_config_section,
            nvos: Nvos::for_switch(&host_info, bmc_injection.clone()),
            nvos_route_owner: Uuid::new_v4(),
            host_info,
            app_context,
            config,
            live_state: Arc::new(RwLock::new(SwitchLiveState::new(&fsm))),
            bmc_injection,
            _bmc_mock: None,
            bmc_state: None,
            bmc_dhcp_info: None,
            bmc_recovery,
            fsm,
            actions: actions.into_iter().collect(),
            first_run_delay,
            run_alarm: None,
            power_cycle_alarm: None,
            dhcp_retry_alarm: None,
        }
    }

    pub(crate) fn from_persisted(
        persisted: PersistedDevice,
        machine_config_section: String,
        app_context: Arc<MachineATronContext>,
        config: Arc<MachineConfig>,
        hw_mac_addr_pool: MacAddressPoolConfig,
    ) -> Self {
        let host_info = HostMachineInfo {
            hw_type: persisted.hw_type,
            rack_placement: config.rack_placement,
            bmc_mac_address: persisted.bmc_mac_address,
            serial: persisted.serial.clone(),
            dpus: Vec::new(),
            non_dpu_mac_address: persisted.non_dpu_mac_address,
            nvos_mac_addresses: persisted.nvos_mac_addresses.clone(),
            switch_serial_number: persisted.switch_serial_number.clone(),
            hw_mac_addr_pool,
            delta_psu_power: None,
            initial_host_firmware: None,
            desired_host_firmware: None,
        };
        let (fsm, actions) = SwitchFsm::init(true);
        let first_run_delay = Some(first_run_offset(config.run_interval_idle));
        let mut live_state = SwitchLiveState::new(&fsm);
        live_state.bmc_persistence =
            crate::bmc_mock_wrapper::BmcPersistence::from_saved(persisted.bmc_state);
        let bmc_injection = Arc::new(InjectionStore::new());
        // The NVOS keeps the password a rotation set, as the BMC keeps its
        // accounts, or NICo's stored credentials stop working on a restart.
        let nvos = Nvos::for_switch(&host_info, bmc_injection.clone());
        if let (Some(nvos), Some(admin)) = (&nvos, &persisted.nvos_admin)
            && let Err(error) = nvos.state.set_password(&admin.username, &admin.password)
        {
            tracing::warn!(
                device_id = %persisted.mat_id,
                error = %error,
                "Persisted NVOS credentials name a user the switch's NVOS does not have",
            );
        }
        let bmc_recovery = app_context.bmc_dhcp_recovery(Duration::ZERO);
        Self {
            mat_id: persisted.mat_id,
            machine_config_section,
            nvos,
            nvos_route_owner: Uuid::new_v4(),
            host_info,
            app_context,
            config,
            live_state: Arc::new(RwLock::new(live_state)),
            bmc_injection,
            _bmc_mock: None,
            bmc_state: None,
            bmc_dhcp_info: None,
            bmc_recovery,
            fsm,
            actions: actions.into_iter().collect(),
            first_run_delay,
            run_alarm: None,
            power_cycle_alarm: None,
            dhcp_retry_alarm: None,
        }
    }

    pub(crate) fn start(mut self, paused: bool) -> SwitchHandle {
        self.fsm_event(if paused { Event::Pause } else { Event::Resume });
        let mat_id = self.mat_id;
        let live_state = self.live_state.clone();
        let host_info = self.host_info.clone();
        let machine_config_section = self.machine_config_section.clone();
        let bmc_injection = self.bmc_injection.clone();
        let nvos_state = self.nvos.as_ref().map(|nvos| nvos.state.clone());
        let (actor, mailbox) = Actor::new();

        let join_handle = tokio::task::Builder::new()
            .name(&format!("Switch {mat_id}"))
            .spawn(actor.run(self))
            .unwrap();
        mailbox.send(SwitchMessage::Run).ok();

        SwitchHandle(Arc::new(SwitchActorHandle {
            mailbox,
            join_handle: Mutex::new(Some(join_handle)),
            mat_id,
            live_state,
            host_info,
            machine_config_section,
            bmc_injection,
            nvos_state,
        }))
    }

    async fn process_state(&mut self, mailbox: &ActorMailbox<SwitchMessage>) -> ActorResult {
        if self.fsm.is_paused() {
            if let Some(alarm_id) = self.run_alarm.take() {
                mailbox.cancel(alarm_id);
            }
            return ActorResult::Noop;
        }
        if self.bmc_recovery.next_attempt_in().is_zero() {
            let info = MachineInfo::Host(self.host_info.clone());
            if let Some(info) = self
                .bmc_recovery
                .advance(
                    &self.app_context.bmc_registry,
                    &self.app_context.dhcp_client,
                    DhcpRequestInfo {
                        mac_address: self.host_info.bmc_mac_address,
                        relay_address: self.config.bmc_dhcp_relay_address,
                        vendor_class: vendor_class(&info, DhcpRequester::Bmc),
                    },
                )
                .await
            {
                self.live_state.write().unwrap().bmc_ip = Some(info.ip_address);
                self.bmc_dhcp_info = Some(info);
            }
        }
        if let Some(delay) = self.first_run_delay.take() {
            self.schedule_run(mailbox, delay);
            return ActorResult::Noop;
        }

        let sleep_duration = if let Some(duration) = self.process_actions(mailbox).await {
            duration
        } else {
            self.config.run_interval_idle
        };
        self.schedule_run(
            mailbox,
            jitter_interval(sleep_duration).min(self.bmc_recovery.next_attempt_in()),
        );
        ActorResult::Noop
    }

    async fn process_actions(&mut self, mailbox: &ActorMailbox<SwitchMessage>) -> Option<Duration> {
        while let Some(action) = self.actions.front().copied() {
            self.update_live_state();
            match action {
                Action::Dhcp(DhcpEndpoint::Bmc) => match self.bmc_dhcp_discovery().await {
                    Ok(dhcp_info) => {
                        self.bmc_dhcp_info = Some(dhcp_info);
                        self.actions.pop_front();
                        self.fsm_event(Event::DhcpComplete);
                    }
                    Err(error) => {
                        tracing::warn!(
                            device_id = %self.mat_id,
                            error = %error,
                            "Switch BMC DHCP failed",
                        );
                        self.actions.pop_front();
                        self.fsm_event(Event::dhcp_failed());
                    }
                },
                Action::Dhcp(DhcpEndpoint::Nvos) => match self.nvos_dhcp_discovery().await {
                    Ok(dhcp_info) => {
                        // NVOS answers NVUE at its lease, as the BMC answers
                        // Redfish at its own.
                        self.mount_nvos(dhcp_info.ip_address).await;
                        self.actions.pop_front();
                        self.fsm_event(Event::DhcpComplete);
                    }
                    Err(error) => {
                        tracing::warn!(
                            device_id = %self.mat_id,
                            error = %error,
                            "Switch NVOS DHCP failed",
                        );
                        self.actions.pop_front();
                        self.fsm_event(Event::dhcp_failed());
                    }
                },
                Action::ScheduleDhcpRetry { delay } => {
                    tracing::debug!(
                        device_id = %self.mat_id,
                        retry_delay_milliseconds = delay.as_millis(),
                        "scheduled switch DHCP retry"
                    );
                    self.dhcp_retry_alarm = Some(
                        mailbox
                            .replace_alarm(
                                self.dhcp_retry_alarm.take(),
                                saturating_add_duration_to_instant(
                                    Instant::now().into_std(),
                                    delay,
                                ),
                                SwitchMessage::DhcpRetryExpired,
                            )
                            .expect("running actor mailbox must be open"),
                    );
                    self.actions.pop_front();
                }
                Action::CancelDhcpRetry => {
                    if let Some(alarm_id) = self.dhcp_retry_alarm.take() {
                        mailbox.cancel(alarm_id);
                    }
                    self.actions.pop_front();
                }
                Action::SetupBmc => match self.setup_bmc(mailbox).await {
                    Ok(()) => {
                        self.actions.pop_front();
                    }
                    Err(error) => {
                        tracing::warn!(
                            device_id = %self.mat_id,
                            error = %error,
                            "Switch BMC startup failed",
                        );
                        return Some(self.config.run_interval_working);
                    }
                },
                Action::StopNvos => {
                    self.unmount_nvos().await;
                    self.actions.pop_front();
                }
                Action::SetTimer(Timer::PowerCycle) => {
                    self.power_cycle_alarm = Some(
                        mailbox
                            .replace_alarm(
                                self.power_cycle_alarm.take(),
                                (Instant::now() + POWER_CYCLE_DELAY).into_std(),
                                SwitchMessage::PowerCycleExpired,
                            )
                            .expect("running actor mailbox must be open"),
                    );
                    self.actions.pop_front();
                }
                Action::CancelTimer(Timer::PowerCycle) => {
                    if let Some(alarm_id) = self.power_cycle_alarm.take() {
                        mailbox.cancel(alarm_id);
                    }
                    self.actions.pop_front();
                }
            }
        }
        self.update_live_state();
        None
    }

    fn schedule_run(&mut self, mailbox: &ActorMailbox<SwitchMessage>, duration: Duration) {
        self.run_alarm = Some(
            mailbox
                .replace_alarm(
                    self.run_alarm.take(),
                    saturating_add_duration_to_instant(Instant::now().into_std(), duration),
                    SwitchMessage::Run,
                )
                .expect("running actor mailbox must be open"),
        );
    }

    async fn bmc_dhcp_discovery(&self) -> crate::dhcp_wrapper::DhcpRelayResult<DhcpResponseInfo> {
        let machine_info = MachineInfo::Host(self.host_info.clone());
        self.app_context
            .dhcp_client
            .request_ip(DhcpRequestInfo {
                mac_address: self.host_info.bmc_mac_address,
                relay_address: self.config.bmc_dhcp_relay_address,
                vendor_class: vendor_class(&machine_info, DhcpRequester::Bmc),
            })
            .await
    }

    async fn nvos_dhcp_discovery(&self) -> eyre::Result<DhcpResponseInfo> {
        let [nvos_mac_address] = self.host_info.nvos_mac_addresses.as_slice() else {
            eyre::bail!(
                "switch must have exactly one NVOS MAC address, found {}",
                self.host_info.nvos_mac_addresses.len(),
            );
        };

        Ok(self
            .app_context
            .dhcp_client
            .request_ip(DhcpRequestInfo {
                mac_address: *nvos_mac_address,
                relay_address: self.config.underlay_dhcp_relay_address,
                // No DHCP option 60 value has been verified for NVOS.
                vendor_class: None,
            })
            .await?)
    }

    async fn setup_bmc(
        &mut self,
        mailbox: &ActorMailbox<SwitchMessage>,
    ) -> Result<(), MachineStateError> {
        let dhcp_info = self
            .bmc_dhcp_info
            .as_ref()
            .ok_or(MachineStateError::NoBmcDhcpInfo)?;
        let machine_info = MachineInfo::Host(self.host_info.clone());
        let bmc_mock = BmcMockWrapper::new(
            &machine_info,
            self.app_context.clone(),
            Arc::new(SwitchCallbacks {
                state: self.live_state.clone(),
                mailbox: mailbox.clone(),
            }),
            Arc::new(SwitchHostname),
            self.mat_id,
            self.bmc_injection.clone(),
            // no lifecycle timing profile for this device kind yet
            None,
        );
        if let Some(password) = self.app_context.app_config.host_bmc_password.as_deref() {
            bmc_mock
                .state()
                .account_service_state
                .change_factory_default_password(password);
        }

        {
            let mut live_state = self.live_state.write().unwrap();
            live_state.bmc_persistence.restore(bmc_mock.state())?;
            live_state.bmc_persistence.attach(bmc_mock.state());
        }
        self.bmc_state = Some(bmc_mock.state().clone());
        self.update_live_state();

        let bmc_handle = {
            self.bmc_recovery
                .mount(
                    &self.app_context.bmc_registry,
                    dhcp_info.ip_address,
                    bmc_mock.router().clone(),
                )
                .await;
            bmc_mock.start().await?.map(Arc::new)
        };

        if let Some(ssh_host_key) = bmc_handle
            .as_ref()
            .and_then(|handle| handle.ssh_handle.as_ref())
            .map(|handle| handle.host_pubkey.clone())
        {
            self.live_state.write().unwrap().ssh_host_key = Some(ssh_host_key);
        }

        {
            let mut state = self.live_state.write().unwrap();
            state.bmc_ip = Some(dhcp_info.ip_address);
            state.ipmi_port = bmc_handle.as_ref().and_then(|handle| handle.ipmi_port());
            state.ssh_endpoint_port = bmc_handle
                .as_ref()
                .and_then(|handle| handle.ssh_endpoint_port());
        }
        self._bmc_mock = bmc_handle;
        Ok(())
    }

    fn set_system_power(&mut self, request: ResourceResetType) -> Result<(), ActionError> {
        use ResourceResetType::*;

        let was_powered = self.fsm.power_state() == PowerState::On;
        match request {
            On | ForceOn => self.fsm_event(Event::PowerOn),
            GracefulShutdown | ForceOff => self.fsm_event(Event::PowerOff),
            GracefulRestart | ForceRestart | PowerCycle => self.fsm_event(Event::PowerCycle),
            _ => {
                return Err(ActionError::BadRequest(eyre::eyre!(
                    "machine-a-tron mock: unsupported power request {:?}",
                    request
                )));
            }
        }
        if was_powered
            && self.fsm.power_state() == PowerState::Off
            && matches!(request, GracefulRestart | ForceRestart | PowerCycle)
        {
            self.live_state.write().unwrap().reboot_generation += 1;
        }
        self.update_live_state();
        Ok(())
    }

    fn fsm_event(&mut self, event: Event) {
        if matches!(event, Event::PowerOff | Event::PowerCycle) {
            abandon_nvos_dhcp_on_power_change(&mut self.actions);
        }

        let previous_state = self.fsm;
        let (next_state, actions) = self.fsm.event(event);
        tracing::info!(
            ?previous_state,
            ?event,
            ?next_state,
            ?actions,
            "Switch FSM step",
        );
        self.actions.extend(actions);
        self.fsm = next_state;
    }

    fn update_live_state(&self) {
        let mut state = self.live_state.write().unwrap();
        state.power_state = self.fsm.power_state();
        state.state = self.fsm.state_string();
        if let Some(bmc) = &self.bmc_state {
            bmc.system_state.set_power_state(state.power_state);
        }
    }

    /// Answers NVUE at `nvos_ip`. A route a previous lease held moves in
    /// the same registry update, so no request finds the old route gone and
    /// the new one not yet there, and the address the switch reports goes
    /// straight from the old lease to the new.
    async fn mount_nvos(&self, nvos_ip: Ipv4Addr) {
        let previous = self.live_state.read().unwrap().nvos_ip;
        if let Some(nvos) = &self.nvos {
            self.app_context
                .bmc_registry
                .mount(
                    self.nvos_route_owner,
                    previous,
                    nvos_ip,
                    nvos.router.clone(),
                )
                .await;
        }
        self.live_state.write().unwrap().nvos_ip = Some(nvos_ip);
    }

    /// Stops answering NVUE at the NVOS lease, if NVOS held one, and forgets
    /// the lease.
    async fn unmount_nvos(&self) {
        let nvos_ip = self.live_state.write().unwrap().nvos_ip.take();
        if let Some(nvos_ip) = nvos_ip {
            self.app_context
                .bmc_registry
                .unmount(self.nvos_route_owner, nvos_ip)
                .await;
        }
    }
}

#[derive(Debug)]
enum SwitchMessage {
    Run,
    PowerCycleExpired,
    DhcpRetryExpired,
    SetPaused(bool),
    #[cfg(test)]
    InboxBarrier(tokio::sync::oneshot::Sender<()>),
    Bmc(BmcCommand),
    Stop,
}

impl ActorCallbacks<SwitchMessage> for SwitchActor {
    async fn message(
        &mut self,
        mailbox: &ActorMailbox<SwitchMessage>,
        message: SwitchMessage,
    ) -> ActorResult {
        match message {
            SwitchMessage::Run => self.run_alarm = None,
            SwitchMessage::PowerCycleExpired => {
                self.power_cycle_alarm = None;
                self.fsm_event(Event::TimerAlert(Timer::PowerCycle));
            }
            SwitchMessage::DhcpRetryExpired => {
                self.dhcp_retry_alarm = None;
                self.fsm_event(Event::DhcpRetryExpired);
            }
            SwitchMessage::Stop => return ActorResult::Stop,
            SwitchMessage::SetPaused(paused) => {
                self.fsm_event(if paused { Event::Pause } else { Event::Resume })
            }
            #[cfg(test)]
            SwitchMessage::InboxBarrier(reply) => {
                reply.send(()).ok();
            }
            SwitchMessage::Bmc(BmcCommand::SetSystemPower { request, reply }) => {
                let result = self.set_system_power(request);
                if let Some(reply) = reply {
                    reply.send(result).ok();
                }
            }
            SwitchMessage::Bmc(BmcCommand::DeviceEffect { effect, reply }) => {
                let result = match effect {
                    DeviceEffect::ResetBmcToDefaults(update) => {
                        self.bmc_recovery.reset(update).await
                    }
                    DeviceEffect::AuxPowerCycle => Err(ActionError::BadRequest(eyre::eyre!(
                        "unsupported device effect"
                    ))),
                };
                if let Some(reply) = reply {
                    reply.send(result).ok();
                }
            }
            SwitchMessage::Bmc(BmcCommand::StateRefreshIndication) => {
                self.update_live_state();
            }
        }
        SwitchActor::process_state(self, mailbox).await
    }
}

#[derive(Debug)]
struct SwitchActorHandle {
    mailbox: ActorMailbox<SwitchMessage>,
    join_handle: Mutex<Option<JoinHandle<()>>>,
    mat_id: Uuid,
    live_state: Arc<RwLock<SwitchLiveState>>,
    host_info: HostMachineInfo,
    machine_config_section: String,
    bmc_injection: Arc<InjectionStore>,
    nvos_state: Option<Arc<NvueState>>,
}

#[derive(Debug, Clone)]
pub(crate) struct SwitchHandle(Arc<SwitchActorHandle>);

impl SwitchHandle {
    /// Observes live BMC effects without contacting its leased address.
    /// Returns None when the live BMC resource state is unavailable.
    pub(crate) fn bmc_effect_snapshot(&self) -> Option<bmc_mock::persistence::BmcEffectSnapshot> {
        self.0
            .live_state
            .read()
            .unwrap()
            .bmc_persistence
            .effect_snapshot()
    }

    /// A handle for `host_info` with no actor behind it, already holding an
    /// NVOS lease when `nvos_ip` is given.
    #[cfg(test)]
    pub(crate) fn for_control_test(
        host_info: HostMachineInfo,
        machine_config_section: &str,
        nvos_ip: Option<Ipv4Addr>,
    ) -> Self {
        let (fsm, _actions) = SwitchFsm::init(true);
        let mut live_state = SwitchLiveState::new(&fsm);
        live_state.nvos_ip = nvos_ip;
        let bmc_injection = Arc::new(InjectionStore::new());
        let nvos = Nvos::for_switch(&host_info, bmc_injection.clone());
        Self(Arc::new(SwitchActorHandle {
            mailbox: ActorMailbox::detached(),
            join_handle: Mutex::new(None),
            mat_id: Uuid::new_v4(),
            live_state: Arc::new(RwLock::new(live_state)),
            host_info,
            machine_config_section: machine_config_section.to_string(),
            bmc_injection,
            nvos_state: nvos.map(|nvos| nvos.state),
        }))
    }

    /// Gives the NVOS user `username` the password a completed rotation set,
    /// so NVUE accepts what NICo now stores for the switch.
    pub(crate) fn set_nvos_password(&self, username: &str, password: &str) -> eyre::Result<()> {
        let nvos = self
            .0
            .nvos_state
            .as_ref()
            .ok_or_else(|| eyre::eyre!("the switch's hardware profile serves no NVOS"))?;
        nvos.set_password(username, password)?;
        Ok(())
    }

    /// Restores NVOS factory credentials while leaving BMC and power state alone.
    pub(crate) fn reset_nvos(&self) -> eyre::Result<()> {
        let nvos = self
            .0
            .nvos_state
            .as_ref()
            .ok_or_else(|| eyre::eyre!("the switch's hardware profile serves no NVOS"))?;
        nvos.reset_to_defaults();
        Ok(())
    }

    /// Overrides the switch's NVOS lease for control-router tests.
    #[cfg(test)]
    pub(crate) fn set_control_test_nvos_ip(&self, ip: Option<Ipv4Addr>) {
        self.0.live_state.write().unwrap().nvos_ip = ip;
    }

    pub(crate) fn mat_id(&self) -> Uuid {
        self.0.mat_id
    }

    /// Drive power through the guard the BMC mock uses, so an RMS power
    /// request obeys the same rules as a Redfish one.
    pub(crate) fn set_system_power(&self, request: ResourceResetType) -> Result<(), ActionError> {
        SwitchCallbacks {
            state: self.0.live_state.clone(),
            mailbox: self.0.mailbox.clone(),
        }
        .set_power_state(request)
    }

    pub(crate) fn power_state(&self) -> PowerState {
        self.0.live_state.read().unwrap().power_state
    }

    pub(crate) fn pause(&self) -> eyre::Result<()> {
        self.0.mailbox.send(SwitchMessage::SetPaused(true))?;
        Ok(())
    }

    #[cfg(test)]
    pub(super) async fn pause_and_wait(&self, timeout: Duration) -> eyre::Result<()> {
        self.pause()?;
        let (reply, acknowledged) = tokio::sync::oneshot::channel();
        self.0.mailbox.send(SwitchMessage::InboxBarrier(reply))?;
        tokio::time::timeout(timeout, acknowledged)
            .await
            .wrap_err("timed out waiting for switch pause")?
            .wrap_err("switch stopped before acknowledging pause")?;
        Ok(())
    }

    pub(crate) fn resume(&self) -> eyre::Result<()> {
        self.0.mailbox.send(SwitchMessage::SetPaused(false))?;
        Ok(())
    }

    pub(crate) fn host_info(&self) -> &HostMachineInfo {
        &self.0.host_info
    }

    pub(crate) fn machine_config_section(&self) -> &str {
        &self.0.machine_config_section
    }

    pub(crate) fn status(&self, config: &DeviceStatusConfig) -> DeviceStatus {
        let state = self.0.live_state.read().unwrap();
        DeviceStatus {
            mat_id: self.0.mat_id.to_string(),
            device_kind: DeviceKind::Switch,
            device_id: self.0.mat_id.to_string(),
            machine_id: None,
            hardware_type: Some(self.0.host_info.hw_type),
            mat_state: Some(state.state.to_string()),
            power_state: state.power_state,
            machine_ip: None,
            nvos_ip: state.nvos_ip.map(|ip| ip.to_string()),
            infiniband_ports: None,
            bmc: BmcStatus {
                ip: state.bmc_ip.map(|ip| ip.to_string()),
                redfish: EndpointStatus::redfish(config),
                ipmi: state.ipmi_port.map(EndpointStatus::same_port),
                ssh: state.ssh_endpoint_port.map(EndpointStatus::same_port),
            },
            dpus: Vec::new(),
        }
    }

    pub(crate) fn persisted(&self) -> PersistedDevice {
        let bmc_state = self
            .0
            .live_state
            .read()
            .unwrap()
            .bmc_persistence
            .persisted();
        PersistedDevice {
            hw_type: self.0.host_info.hw_type,
            mat_id: self.0.mat_id,
            machine_config_section: self.0.machine_config_section.clone(),
            bmc_mac_address: self.0.host_info.bmc_mac_address,
            serial: self.0.host_info.serial.clone(),
            dpus: Vec::new(),
            non_dpu_mac_address: self.0.host_info.non_dpu_mac_address,
            nvos_mac_addresses: self.0.host_info.nvos_mac_addresses.clone(),
            switch_serial_number: self.0.host_info.switch_serial_number.clone(),
            observed_machine_id: None,
            installed_os: OsImage::None,
            tpm_ek_certificate: None,
            tpm_ek_private_key: None,
            hw_mac_addr_pool: Some(config::MacAddressPoolConfig {
                base: self.0.host_info.hw_mac_addr_pool.base(),
                host_bits: self.0.host_info.hw_mac_addr_pool.host_bits(),
            }),
            bmc_state,
            active_host_firmware: None,
            nvos_admin: self.0.nvos_state.as_ref().map(|nvos| {
                let (username, password) = nvos.admin_credentials();
                config::PersistedNvosAdmin { username, password }
            }),
        }
    }

    pub(crate) fn bmc_injection_store(&self) -> Arc<InjectionStore> {
        self.0.bmc_injection.clone()
    }

    pub(crate) fn abort(&self) {
        if let Some(join_handle) = self.0.join_handle.lock().unwrap().take() {
            join_handle.abort();
        }
    }

    pub(crate) async fn abort_and_wait(&self) -> eyre::Result<()> {
        self.0.mailbox.send(SwitchMessage::Stop).ok();
        let join_handle = self.0.join_handle.lock().unwrap().take();
        if let Some(join_handle) = join_handle {
            match join_handle.await {
                Ok(()) => {}
                Err(error) if error.is_cancelled() => {}
                Err(error) => return Err(error.into()),
            }
        }
        Ok(())
    }

    pub(crate) fn bmc_ssh_host_pubkey(&self) -> Option<String> {
        self.0.live_state.read().unwrap().ssh_host_key.clone()
    }

    pub(crate) fn bmc_ip(&self) -> Option<Ipv4Addr> {
        self.0.live_state.read().unwrap().bmc_ip
    }

    pub(crate) fn nvos_ip(&self) -> Option<Ipv4Addr> {
        self.0.live_state.read().unwrap().nvos_ip
    }

    pub(crate) fn reboot_generation(&self) -> u64 {
        self.0.live_state.read().unwrap().reboot_generation
    }
}

#[cfg(test)]
mod tests {
    use bmc_mock::HardwareType;
    use carbide_test_support::{Check, check_values};
    use mac_address::MacAddress;

    use super::*;
    use crate::config::PersistedNvosAdmin;

    /// The machine section every test switch is configured by.
    const SWITCH_SECTION: &str = "config";

    /// The MAC pool a test switch tray allocates from.
    fn mac_pool_config() -> MacAddressPoolConfig {
        MacAddressPoolConfig::new(MacAddress::new([2, 0, 0, 0, 1, 0]), 24).unwrap()
    }

    /// A handle to an NVLink switch tray with no actor behind it.
    fn switch_tray_handle() -> SwitchHandle {
        let mut mac_pool = MacAddressPool::new_pool(mac_pool_config());
        let host_info = HostMachineInfo::new(
            HardwareType::NvidiaSwitchN5700Ld,
            Vec::new(),
            &mut mac_pool,
            mac_pool_config(),
        );
        SwitchHandle::for_control_test(host_info, SWITCH_SECTION, None)
    }

    /// The actor a restart resumes from `persisted`.
    fn resumed(persisted: PersistedDevice) -> SwitchActor {
        let app_context = MachineATronContext::for_test();
        let config = app_context.app_config.machines[SWITCH_SECTION].clone();
        SwitchActor::from_persisted(
            persisted,
            SWITCH_SECTION.to_string(),
            app_context,
            config,
            mac_pool_config(),
        )
    }

    /// Whether `actor` routes NVUE at `first` and at `second`.
    async fn routes(actor: &SwitchActor, first: Ipv4Addr, second: Ipv4Addr) -> (bool, bool) {
        let registry = actor.app_context.bmc_registry.read().await;
        (
            registry.contains_key(&first.to_string()),
            registry.contains_key(&second.to_string()),
        )
    }

    /// A restart keeps the NVOS password a rotation set, as it keeps the
    /// BMC's accounts, or NICo's stored credentials stop working.
    #[tokio::test]
    async fn a_resumed_switch_keeps_its_rotated_nvos_password() {
        let handle = switch_tray_handle();
        handle
            .set_nvos_password("admin", "rotated")
            .expect("a switch tray serves NVOS");
        let persisted = handle.persisted();
        assert_eq!(
            persisted.nvos_admin,
            Some(PersistedNvosAdmin {
                username: "admin".to_string(),
                password: "rotated".to_string(),
            })
        );

        let actor = resumed(persisted);
        let nvos = actor.nvos.as_ref().expect("a switch tray serves NVOS");
        assert_eq!(
            nvos.state.admin_credentials(),
            ("admin".to_string(), "rotated".to_string())
        );
    }

    #[tokio::test]
    async fn nvos_factory_reset_persists_without_resetting_bmc_or_power() {
        let handle = switch_tray_handle();
        let nvos = handle.0.nvos_state.as_ref().unwrap();
        let factory_credentials = nvos.admin_credentials();
        let (_, bmc) = bmc_mock::machine_router(
            &MachineInfo::Host(handle.0.host_info.clone()),
            Arc::new(SwitchCallbacks {
                state: handle.0.live_state.clone(),
                mailbox: handle.0.mailbox.clone(),
            }),
            handle.0.mat_id.to_string(),
            true,
            bmc_mock::MachineRouterOptions {
                bmc_reset_duration: Some(Duration::from_secs(60)),
                ..Default::default()
            },
        );
        bmc.account_service_state
            .change_factory_default_password("rotated-bmc-password");
        handle
            .0
            .live_state
            .write()
            .unwrap()
            .bmc_persistence
            .attach(&bmc);
        let bmc_before = bmc.persisted();
        let power_before = handle.power_state();
        handle
            .set_nvos_password(&factory_credentials.0, "rotated")
            .unwrap();

        handle.reset_nvos().unwrap();

        let persisted = handle.persisted();
        assert_eq!(persisted.bmc_state, Some(bmc_before.clone()));
        assert_eq!(bmc.persisted(), bmc_before);
        assert!(!bmc.availability.as_ref().unwrap().is_offline());
        assert_eq!(handle.power_state(), power_before);
        let actor = resumed(persisted);
        assert_eq!(
            actor.nvos.as_ref().unwrap().state.admin_credentials(),
            factory_credentials
        );
    }

    /// An NVOS lease that moves takes its NVUE route along with no moment in
    /// which the switch has no NVOS address; a lease that stays keeps its
    /// route; stopping NVOS drops it.
    #[tokio::test]
    async fn an_nvos_lease_that_moves_takes_its_route_along() {
        let actor = resumed(switch_tray_handle().persisted());
        let first = Ipv4Addr::new(192, 168, 128, 10);
        let second = Ipv4Addr::new(192, 168, 128, 11);
        let nvos_ip = |actor: &SwitchActor| actor.live_state.read().unwrap().nvos_ip;

        actor.mount_nvos(first).await;
        assert_eq!(routes(&actor, first, second).await, (true, false));
        assert_eq!(nvos_ip(&actor), Some(first));

        actor.mount_nvos(second).await;
        assert_eq!(routes(&actor, first, second).await, (false, true));
        assert_eq!(nvos_ip(&actor), Some(second));

        actor.mount_nvos(second).await;
        assert_eq!(routes(&actor, first, second).await, (false, true));

        actor.unmount_nvos().await;
        assert_eq!(routes(&actor, first, second).await, (false, false));
        assert_eq!(nvos_ip(&actor), None);
    }

    /// The exact Redfish reset used by decommission must reach the switch actor,
    /// remove NVUE during the power drop and restart NVOS DHCP after the timer.
    #[tokio::test]
    async fn redfish_restarts_switch_nvos() {
        use axum::body::{Body, to_bytes};
        use axum::http::{Request, StatusCode};
        use serde_json::{Value, json};
        use tower::ServiceExt;

        const SYSTEM: &str = "/redfish/v1/Systems/System_0";
        const RESET: &str = "/redfish/v1/Systems/System_0/Actions/ComputerSystem.Reset";

        async fn system(router: &Router) -> Value {
            let response = router
                .clone()
                .oneshot(Request::builder().uri(SYSTEM).body(Body::empty()).unwrap())
                .await
                .unwrap();
            assert_eq!(response.status(), StatusCode::OK);
            serde_json::from_slice(&to_bytes(response.into_body(), usize::MAX).await.unwrap())
                .unwrap()
        }

        for hardware in [
            HardwareType::NvidiaSwitchNd5200Ld,
            HardwareType::NvidiaSwitchN5700Ld,
        ] {
            let mut persisted = switch_tray_handle().persisted();
            persisted.hw_type = hardware;
            let mut actor = resumed(persisted);
            // Begin at the same state as a switch with successful initial leases.
            actor.first_run_delay = None;
            actor.fsm_event(Event::Resume);
            actor.fsm_event(Event::DhcpComplete);
            actor.fsm_event(Event::DhcpComplete);
            actor.actions.clear();
            let nvos_ip = Ipv4Addr::new(192, 168, 128, 10);
            actor.mount_nvos(nvos_ip).await;
            let live = actor.live_state.clone();
            let registry = actor.app_context.bmc_registry.clone();
            let (runner, mailbox) = Actor::new();
            let (router, bmc) = bmc_mock::machine_router(
                &MachineInfo::Host(actor.host_info.clone()),
                Arc::new(SwitchCallbacks {
                    state: live.clone(),
                    mailbox,
                }),
                actor.mat_id.to_string(),
                false,
                Default::default(),
            );
            actor.bmc_state = Some(bmc);
            actor.update_live_state();
            let task = tokio::spawn(runner.run(actor));
            let before = system(&router).await;
            assert_eq!(before["PowerState"], "On", "{hardware}");
            assert_eq!(before["Actions"]["#ComputerSystem.Reset"]["target"], RESET);
            let reset = || {
                Request::builder()
                    .method("POST")
                    .uri(RESET)
                    .header("content-type", "application/json")
                    .body(Body::from(json!({"ResetType": "ForceRestart"}).to_string()))
                    .unwrap()
            };
            assert_eq!(
                router.clone().oneshot(reset()).await.unwrap().status(),
                StatusCode::OK
            );
            tokio::time::timeout(Duration::from_secs(2), async {
                loop {
                    let stopped = {
                        let state = live.read().unwrap();
                        state.power_state == PowerState::Off && state.nvos_ip.is_none()
                    };
                    if stopped && !registry.read().await.contains_key(&nvos_ip.to_string()) {
                        break;
                    }
                    tokio::time::sleep(Duration::from_millis(5)).await;
                }
            })
            .await
            .expect("reset did not stop NVOS");
            assert_eq!(system(&router).await["PowerState"], "Off");
            assert_eq!(live.read().unwrap().reboot_generation, 1);
            // A rejected restart while off must not manufacture a second reboot.
            assert_eq!(
                router.clone().oneshot(reset()).await.unwrap().status(),
                StatusCode::BAD_REQUEST
            );
            // The power drop and route removal are visible. Advance the restart
            // timer, then resume real time before polling for completion.
            tokio::time::pause();
            tokio::time::advance(POWER_CYCLE_DELAY).await;
            tokio::time::resume();
            tokio::time::timeout(POWER_CYCLE_DELAY + Duration::from_secs(2), async {
                loop {
                    if live.read().unwrap().power_state == PowerState::On {
                        break;
                    }
                    tokio::time::sleep(Duration::from_millis(5)).await;
                }
            })
            .await
            .expect("switch did not restart after its power cycle");
            assert_eq!(system(&router).await["PowerState"], "On");
            {
                let state = live.read().unwrap();
                assert_eq!(state.state, "NvosInit");
                assert_eq!(state.nvos_ip, None);
                assert_eq!(state.reboot_generation, 1);
            }
            // No API serves this unit fixture. NVOS stays unmounted pending DHCP.
            // The Core integration test proves suppression acknowledgement and rebuild.
            task.abort();
            assert!(task.await.unwrap_err().is_cancelled());
        }
    }

    #[tokio::test]
    async fn first_run_offset_waits_for_resume() {
        let app_context = MachineATronContext::for_test();
        let config = app_context.app_config.machines["config"].clone();
        let mac = MacAddress::new([2, 0, 0, 0, 0, 0]);
        let mut mac_pool = MacAddressPool::new_pool(MacAddressPoolConfig::new(mac, 24).unwrap());
        let mut actor = SwitchActor::new(
            app_context,
            "config".to_string(),
            config,
            &mut mac_pool,
            MacAddressPoolConfig::new(mac, 24).unwrap(),
        );
        let (_actor_task, mailbox) = Actor::new();

        actor.fsm_event(Event::Pause);
        actor.process_state(&mailbox).await;
        assert!(actor.first_run_delay.is_some());
        assert!(actor.run_alarm.is_none());

        actor.fsm_event(Event::Resume);
        actor.process_state(&mailbox).await;
        assert!(actor.first_run_delay.is_none());
        assert!(actor.run_alarm.is_some());
        assert_eq!(
            actor.actions.front(),
            Some(&Action::Dhcp(DhcpEndpoint::Bmc))
        );
    }

    #[test]
    fn power_change_abandons_queued_nvos_dhcp() {
        check_values(
            [
                Check {
                    scenario: "queued NVOS DHCP is abandoned",
                    input: vec![Action::Dhcp(DhcpEndpoint::Nvos)],
                    expect: vec![],
                },
                Check {
                    scenario: "unrelated actions remain queued",
                    input: vec![Action::Dhcp(DhcpEndpoint::Bmc), Action::SetupBmc],
                    expect: vec![Action::Dhcp(DhcpEndpoint::Bmc), Action::SetupBmc],
                },
            ],
            |actions| {
                let mut actions = VecDeque::from(actions);
                abandon_nvos_dhcp_on_power_change(&mut actions);
                Vec::from(actions)
            },
        );
    }
}
