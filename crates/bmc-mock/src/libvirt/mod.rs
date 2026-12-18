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

use std::collections::BTreeMap;
use std::ffi::OsString;
use std::future::Future;
use std::path::PathBuf;
use std::pin::Pin;
use std::process::Output;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, RwLock, Weak};
use std::time::Duration;

use nv_redfish::schema::computer_system::BootSourceOverrideEnabled;
use nv_redfish::schema::resource::PowerState;
use tokio::sync::{mpsc, oneshot, watch};
use tokio::task::JoinSet;
use tokio::time::Instant;
use tokio_util::sync::{CancellationToken, DropGuard};

use crate::actor::{Actor, ActorCallbacks, ActorMailbox, ActorResult, AlarmId};
use crate::persistence::PersistenceError;
use crate::redfish::computer_system::{SingleSystemState, SystemState};
use crate::state::boot::source_override::BootSourceOverride;
use crate::{
    ActionError, BmcEvent, BmcResetUpdate, BmcState, BootOptionKind, Callbacks, DeviceEffect,
    ResourceResetType, VirtualMediaContents, VirtualMediaUpdate, validate_power_reset,
};

mod commands;
mod device_xml;
mod domain_xml;
mod media_lifecycle;
mod persistence;
mod virsh;
mod xml;
use commands::{DomainConfiguration, VirshCommand};
use media_lifecycle::MediaLifecycle;
use persistence::StateFile;
use virsh::Virsh;

/// Maximum duration of one virsh attempt, including output collection.
const VIRSH_COMMAND_TIMEOUT: Duration = Duration::from_secs(30);
/// How long an AC power cycle waits for the embedding application's tray power
/// cycle; see [`LibvirtCallbacks::with_tray_power_cycle`]. Redfish clients commonly
/// give a request 60 seconds, and the forced power-off comes out of the same budget.
const TRAY_POWER_CYCLE_TIMEOUT: Duration = Duration::from_secs(45);

/// Additional grace period for reaping after a kill request, independent of the command deadline.
const VIRSH_CLEANUP_TIMEOUT: Duration = Duration::from_secs(5);

/// Per power request, allow one five-second poll delay, a 30-second virsh
/// attempt and five seconds of cleanup to obtain the first recognized state.
/// Expiry fails before enqueueing a power command. Backend polling continues.
const INITIALIZATION_WAIT: Duration = Duration::from_secs(40);

/// Delay after each periodic observation; the actor retains at most one polling alarm.
const POWER_POLL_INTERVAL: Duration = Duration::from_secs(5);
const PERSISTENCE_RETRY_INTERVAL: Duration = Duration::from_secs(1);

#[derive(Debug)]
struct PowerObservation {
    state: PowerState,
    cycling: bool,
}

pub struct LibvirtActor {
    actor: Actor<LibvirtMessage>,
    mailbox: ActorMailbox<LibvirtMessage>,
    config: Config,
    refresh_pending: Arc<AtomicBool>,
    power_state: Arc<RwLock<PowerObservation>>,
    initialized: watch::Sender<bool>,
}

impl LibvirtActor {
    /// Creates an unstarted libvirt actor and its callbacks.
    /// Call `run` to initialize the backend and spawn it in the owner's supervised task set.
    pub fn new(config: Config, guard: DropGuard) -> (Self, LibvirtCallbacks) {
        let refresh_pending = Arc::new(AtomicBool::new(false));
        let power_state = Arc::new(RwLock::new(PowerObservation {
            state: PowerState::Off,
            cycling: false,
        }));
        let (actor, mailbox) = Actor::new();
        let (initialized, initialization) = watch::channel(false);
        let virtual_media_returns_when_queued = config.virtual_media_returns_when_queued;
        (
            LibvirtActor {
                actor,
                mailbox: mailbox.clone(),
                config,
                refresh_pending: refresh_pending.clone(),
                power_state: power_state.clone(),
                initialized,
            },
            LibvirtCallbacks {
                mailbox,
                refresh_pending,
                power_state,
                initialized: initialization,
                tray_power: None,
                virtual_media_returns_when_queued,
                _stop: guard,
            },
        )
    }

    /// Loads saved state and runs the supervised backend. The owner retains the
    /// state Arc for the serving lifetime. Lifecycle publication uses only Weak
    /// access, so it cannot keep the callbacks and backend alive.
    pub async fn run(
        self,
        bmc_state: &Arc<BmcState<LibvirtCallbacks>>,
        tasks: &mut JoinSet<()>,
        stop: CancellationToken,
    ) -> eyre::Result<()> {
        let persistence = self
            .config
            .state_file
            .as_ref()
            .map(|path| StateFile::load(path.clone(), bmc_state))
            .transpose()?;
        let mut backend = LibvirtBackend {
            persistence,
            persistence_retry: None,
            config: self.config,
            restore_boot_after_power_on: false,
            system_state: None,
            bmc_state: Arc::downgrade(bmc_state),
            last_observed_power: None,
            boot_pending: None,
            initialized: self.initialized,
            applied_state: AppliedState::default(),
            refresh_pending: self.refresh_pending,
            power_state: self.power_state,
        };
        backend.init(bmc_state.system_state.clone()).await?;
        backend.save_state()?;
        self.mailbox
            .send_at(
                (Instant::now() + POWER_POLL_INTERVAL).into(),
                LibvirtMessage::PollPower,
            )
            .expect("unstarted actor mailbox must be open");
        let fut = self.actor.run(backend);
        tasks.spawn(async move {
            stop.run_until_cancelled(fut).await;
        });
        Ok(())
    }
}

#[derive(Clone, Debug)]
pub struct Config {
    /// Optional standalone BMC snapshot file. Loaded before actor startup and saved on Refresh.
    pub state_file: Option<PathBuf>,
    pub virsh_path: PathBuf,
    pub uri: String,
    pub domain: String,
    pub virtual_media_targets: BTreeMap<String, String>,
    /// Whether the connection recreates the guest from its persistent definition
    /// on reboot and reset, as on start. When set, the backend applies the
    /// effective boot order before a restart and treats a completed restart as a
    /// boot from the saved configuration, which consumes a one-time boot override.
    /// Native libvirt keeps the running configuration across a restart; leave this
    /// unset for it.
    pub restart_loads_persistent_definition: bool,
    /// Deadline for a command that changes virtual media, in place of the 30-second
    /// deadline of other commands. A connection that imports the image when it is
    /// inserted, instead of opening it in place, can need longer for a large image.
    /// `None` keeps the 30-second deadline.
    pub virtual_media_timeout: Option<Duration>,
    /// Answer `InsertMedia` and `EjectMedia` once the change is queued, as a BMC that attaches
    /// a remote image at once, instead of once the backend has applied it. The drive reports
    /// the requested contents at once; the actor applies the change in order, so a later
    /// power command runs after it. A failed insert triggers an eject. If an eject fails,
    /// the drive reports its last confirmed contents. Use this for a connection that imports
    /// the whole image and can take longer than a Redfish client waits.
    pub virtual_media_returns_when_queued: bool,
    /// Fetch inserted HTTP(S) media from their URLs again whenever a power command starts the
    /// guest, as a BMC that streams remote media while its host boots. Before each `start`,
    /// `reset` or `reboot` of a power command that applies the BMC's boot order (every Redfish
    /// `ComputerSystem.Reset`), the backend applies each inserted URL medium again, in drive
    /// order, with the same media change and deadline as `InsertMedia`; a power cycle does so
    /// after it has stopped the guest. A restart keeps the guest running meanwhile: its media
    /// change runs before the restart, never during it. The Reset response does not wait for
    /// it. If a medium cannot be applied again, the backend ejects it and reports the drive
    /// empty, so the guest cannot boot a stale copy unreported, and runs the power command; if
    /// the eject fails too, the power command fails. For a connection that imports the whole
    /// image when it is inserted.
    pub reinsert_virtual_media_on_start: bool,
}

/// Backend handle that sends operations to one sequential libvirt actor.
///
/// Commands use an unbounded mailbox. Refresh notifications coalesce into one pending signal.
/// Power observations are published to Redfish, initially Off, updated at actor startup,
/// after power commands and refresh notifications, and by polling with a five-second
/// delay after each attempt. Actor work can delay polling; each virsh attempt has a 30-second
/// deadline, or the configured virtual media deadline for a media change, and up to five
/// seconds of cleanup. Failed or unrecognized observations retain the last state.
/// Power commands wait up to 40 seconds for the first recognized domain observation
/// before validation, then return once enqueued. Expiry returns an internal error
/// without enqueueing. Backend exit closes the readiness channel, and the caller
/// can cancel its wait. A later request can succeed after an observation recovers.
/// Execution failures are logged by the actor.
/// Virtual-media operations await execution and publish Redfish contents only on success.
/// Resets are rejected while a power-cycle command is executing.
/// Dropping the handle cancels the actor. Cancelling `LibvirtActor::run` during
/// initialization interrupts it before the actor task is spawned.
#[derive(Debug)]
pub struct LibvirtCallbacks {
    mailbox: ActorMailbox<LibvirtMessage>,
    refresh_pending: Arc<AtomicBool>,
    power_state: Arc<RwLock<PowerObservation>>,
    initialized: watch::Receiver<bool>,
    tray_power: Option<TrayPower>,
    virtual_media_returns_when_queued: bool,
    _stop: DropGuard,
}

type TrayPowerFuture = Pin<Box<dyn Future<Output = Result<(), ActionError>> + Send>>;

/// Removes power from the rest of the compute tray; see
/// [`LibvirtCallbacks::with_tray_power_cycle`].
struct TrayPower(Box<dyn Fn() -> TrayPowerFuture + Send + Sync>);

impl std::fmt::Debug for TrayPower {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str("TrayPower")
    }
}

#[derive(Debug)]
enum LibvirtMessage {
    PollPower,
    SendPowerCommand {
        reset_type: ResourceResetType,
    },
    SetVirtualMedia {
        update: VirtualMediaUpdate,
        reply: oneshot::Sender<Result<(), ActionError>>,
    },
    ResetBmcToDefaults {
        update: BmcResetUpdate,
        reply: oneshot::Sender<Result<(), ActionError>>,
    },
    Session {
        reply: oneshot::Sender<LibvirtSession>,
    },
    Refresh,
    PersistState,
    Stop(oneshot::Sender<Result<(), PersistenceError>>),
}

/// Exclusive use of the libvirt backend by an embedding application.
///
/// While a session is open, the backend's actor runs only the session's requests:
/// Redfish power commands, media changes, state refreshes and power polling queue
/// behind it in order. Dropping the session ends it. Keep sessions short and do not
/// await another backend operation, such as a Redfish request to this BMC, while
/// holding one: that operation waits for the session to end.
///
/// Requests take `&mut self`, so a session has at most one request outstanding.
/// A request future dropped after its request was sent does not cancel it: the
/// backend finishes the request and discards the reply. The session's channel
/// holds one request, so at most one more waits behind a request that is still
/// running.
#[derive(Debug)]
pub struct LibvirtSession {
    requests: mpsc::Sender<SessionRequest>,
}

#[derive(Debug)]
enum SessionRequest {
    Virsh {
        arguments: Vec<OsString>,
        reply: oneshot::Sender<eyre::Result<Output>>,
    },
    PowerState {
        reply: oneshot::Sender<Option<PowerState>>,
    },
    Power {
        reset_type: ResourceResetType,
        boot_order: SessionBootOrder,
        reply: oneshot::Sender<Result<(), ActionError>>,
    },
}

/// Whether a session's power command applies the BMC's boot order first.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum SessionBootOrder {
    /// Apply the effective Redfish boot order when the command loads the saved
    /// definition, as a Redfish `ComputerSystem.Reset` does.
    Apply,
    /// Leave the domain's boot configuration as the session prepared it. The
    /// resulting boot does not use the BMC's boot configuration, so it leaves a
    /// pending one-time boot override for the next boot that applies it.
    ///
    /// Use it only when the session itself prepared the boot configuration. The
    /// backend cannot tell whether the session changed the saved definition, so a
    /// session that has not changed it should use [`SessionBootOrder::Apply`]: the
    /// boot then uses the effective boot order and consumes a one-time override.
    Keep,
}

impl LibvirtSession {
    async fn request<T>(
        &mut self,
        request: impl FnOnce(oneshot::Sender<T>) -> SessionRequest,
    ) -> Result<T, ActionError> {
        let (reply, response) = oneshot::channel();
        self.requests.send(request(reply)).await.map_err(|error| {
            ActionError::Internal(eyre::eyre!("libvirt session closed: {error}"))
        })?;
        response
            .await
            .map_err(|error| ActionError::Internal(error.into()))
    }

    /// Runs the configured virsh as `virsh --connect URI ARGUMENTS...` and returns
    /// its output when it exits successfully. The arguments are passed unchanged;
    /// they name the domain themselves.
    pub async fn virsh(
        &mut self,
        arguments: impl IntoIterator<Item = impl Into<OsString>>,
    ) -> Result<Output, ActionError> {
        let arguments = arguments.into_iter().map(Into::into).collect();
        self.request(|reply| SessionRequest::Virsh { arguments, reply })
            .await?
            .map_err(ActionError::Internal)
    }

    /// Observes the domain's power state, as the backend's polling does. `None`
    /// means the state could not be read or was not recognized.
    pub async fn power_state(&mut self) -> Result<Option<PowerState>, ActionError> {
        self.request(|reply| SessionRequest::PowerState { reply })
            .await
    }

    /// Runs a power command as a Redfish `ComputerSystem.Reset` would, with
    /// lifecycle publication and, for [`SessionBootOrder::Apply`], boot-order
    /// handling, and returns its outcome instead of only enqueueing it. Unlike a
    /// Redfish request, the command is not validated against the published power
    /// state first.
    pub async fn power(
        &mut self,
        reset_type: ResourceResetType,
        boot_order: SessionBootOrder,
    ) -> Result<(), ActionError> {
        self.request(|reply| SessionRequest::Power {
            reset_type,
            boot_order,
            reply,
        })
        .await?
    }
}

struct LibvirtBackend {
    persistence: Option<StateFile>,
    persistence_retry: Option<AlarmId>,
    config: Config,
    restore_boot_after_power_on: bool,
    system_state: Option<Weak<SystemState<LibvirtCallbacks>>>,
    bmc_state: Weak<BmcState<LibvirtCallbacks>>,
    last_observed_power: Option<PowerState>,
    boot_pending: Option<BootKind>,
    initialized: watch::Sender<bool>,
    applied_state: AppliedState,
    refresh_pending: Arc<AtomicBool>,
    power_state: Arc<RwLock<PowerObservation>>,
}

#[derive(Clone, Copy)]
enum BootKind {
    Warm,
    Cold,
}

#[derive(Clone, Debug, Default, Eq, PartialEq)]
struct AppliedState {
    persistent_boot_selection: Option<BootOptionKind>,
    boot_source_override: BootSourceOverride,
}

impl LibvirtBackend {
    fn save_state(&mut self) -> Result<(), PersistenceError> {
        if let Some(persistence) = &mut self.persistence {
            persistence.save()?;
        }
        Ok(())
    }

    fn persist(&mut self, mailbox: &ActorMailbox<LibvirtMessage>) {
        if let Some(alarm) = self.persistence_retry.take() {
            mailbox.cancel(alarm);
        }
        if let Err(error) = self.save_state() {
            tracing::warn!(error = %error, "BMC state save failed; retrying");
            self.persistence_retry = Some(
                mailbox
                    .send_at(
                        (Instant::now() + PERSISTENCE_RETRY_INTERVAL).into(),
                        LibvirtMessage::PersistState,
                    )
                    .expect("running actor mailbox must be open"),
            );
        }
    }

    async fn init(&mut self, state: Arc<SystemState<LibvirtCallbacks>>) -> eyre::Result<()> {
        let controlled_system = state
            .controlled_system()
            .ok_or_else(|| eyre::eyre!("libvirt backend has no controlled ComputerSystem"))?;
        let applied = AppliedState::from(controlled_system);
        self.apply_persistent_boot_selection(applied.persistent_boot_selection)
            .await?;
        if let Some(media) = controlled_system.virtual_media() {
            let lifecycle = MediaLifecycle::new(self.virsh(), &self.config.virtual_media_targets);
            for device_id in media.device_ids() {
                lifecycle.ensure_device(device_id).await?;
            }
        }
        self.system_state = Some(Arc::downgrade(&state));
        self.applied_state = applied;
        self.publish_power_state(PowerState::Off);
        self.refresh_power_state().await;
        Ok(())
    }

    fn virsh(&self) -> Virsh<'_> {
        Virsh {
            path: &self.config.virsh_path,
            uri: &self.config.uri,
            domain: &self.config.domain,
            media_timeout: self
                .config
                .virtual_media_timeout
                .unwrap_or(VIRSH_COMMAND_TIMEOUT),
        }
    }

    async fn restore_boot_after_start(&mut self) -> eyre::Result<()> {
        if self.restore_boot_after_power_on {
            self.restore_persistent_boot_order().await?;
            self.restore_boot_after_power_on = false;
        }
        Ok(())
    }

    async fn restore_persistent_boot_order(&self) -> eyre::Result<()> {
        let selection = self
            .system_state
            .as_ref()
            .and_then(Weak::upgrade)
            .and_then(|state| {
                state
                    .controlled_system()
                    .and_then(SingleSystemState::resolve_persistent_boot_selection)
            });
        self.apply_persistent_boot_selection(selection).await
    }

    async fn reapply_effective_boot_order(&mut self) -> Result<(), ActionError> {
        let Some(state) = self.system_state.as_ref().and_then(Weak::upgrade) else {
            return Err(ActionError::Internal(eyre::eyre!(
                "libvirt backend is not bound to BMC mock state"
            )));
        };
        let Some(system) = state.controlled_system() else {
            return Err(ActionError::Internal(eyre::eyre!(
                "BMC mock state has no controlled ComputerSystem"
            )));
        };
        let boot_source_override = system.boot_source_override();
        if boot_source_override_is_active(&boot_source_override) {
            self.apply_boot_source_override(&boot_source_override).await
        } else {
            self.apply_persistent_boot_selection(system.resolve_persistent_boot_selection())
                .await
                .map_err(ActionError::Internal)
        }
    }

    async fn apply_persistent_boot_selection(
        &self,
        selection: Option<BootOptionKind>,
    ) -> eyre::Result<()> {
        match selection {
            Some(BootOptionKind::Disk) => self.apply_boot_devices(&["hd"]).await,
            Some(BootOptionKind::Network) => self.apply_boot_devices(&["network", "hd"]).await,
            None => Ok(()),
        }
    }

    async fn apply_boot_devices(&self, devices: &[&str]) -> eyre::Result<()> {
        let domain = self
            .virsh()
            .dumpxml(DomainConfiguration::Persistent)
            .await?;
        let command = VirshCommand::boot_order(domain, devices)?;
        self.virsh().execute(command).await.map(drop)
    }

    async fn apply_boot_source_override(
        &mut self,
        boot_source_override: &BootSourceOverride,
    ) -> Result<(), ActionError> {
        let Some(devices) = override_boot_devices(boot_source_override)? else {
            return Ok(());
        };
        self.apply_boot_devices(devices)
            .await
            .map_err(ActionError::Internal)?;
        self.restore_boot_after_power_on =
            boot_source_override.duration == Some(BootSourceOverrideEnabled::Once);
        Ok(())
    }

    async fn reconcile_state(&mut self, desired: AppliedState) -> Result<(), String> {
        let desired_override_active = boot_source_override_is_active(&desired.boot_source_override);
        if desired.boot_source_override != self.applied_state.boot_source_override
            && desired_override_active
        {
            self.apply_boot_source_override(&desired.boot_source_override)
                .await
                .map_err(|error| error.to_string())?;
        } else if !desired_override_active
            && (desired.boot_source_override != self.applied_state.boot_source_override
                || desired.persistent_boot_selection
                    != self.applied_state.persistent_boot_selection)
        {
            self.apply_persistent_boot_selection(desired.persistent_boot_selection)
                .await
                .map_err(|error| error.to_string())?;
        }
        self.applied_state.boot_source_override = desired.boot_source_override;
        self.applied_state.persistent_boot_selection = desired.persistent_boot_selection;
        Ok(())
    }
}

impl<C: Callbacks> From<&SingleSystemState<C>> for AppliedState {
    fn from(system: &SingleSystemState<C>) -> Self {
        Self {
            persistent_boot_selection: system.resolve_persistent_boot_selection(),
            boot_source_override: system.boot_source_override(),
        }
    }
}

/// The libvirt boot devices an override selects, or None when it names no target.
///
/// `UsbCd` is the virtual CD of BMCs that attach it over USB, such as Supermicro's; the domain's
/// virtual media CD-ROM stands in for it, as for `Cd`.
fn override_boot_devices(
    boot_source_override: &BootSourceOverride,
) -> Result<Option<&'static [&'static str]>, ActionError> {
    Ok(Some(
        match (
            boot_source_override.duration,
            boot_source_override.target.as_deref(),
        ) {
            (Some(BootSourceOverrideEnabled::Disabled), _) | (_, Some("None")) => &["hd"][..],
            (_, Some("Cd" | "UsbCd")) => &["cdrom", "hd"][..],
            (_, Some("Hdd")) => &["hd"][..],
            (_, Some("Pxe" | "UefiHttp")) => &["network", "hd"][..],
            (_, Some(target)) => {
                return Err(ActionError::BadRequest(eyre::eyre!(
                    "unsupported boot source override target: {target}"
                )));
            }
            (_, None) => return Ok(None),
        },
    ))
}

/// Whether the drive holds a medium read from an HTTP(S) URL.
fn is_url_medium(contents: &VirtualMediaContents) -> bool {
    match contents {
        VirtualMediaContents::Inserted { image, .. } => {
            url::Url::parse(image).is_ok_and(|url| matches!(url.scheme(), "http" | "https"))
        }
        VirtualMediaContents::Empty => false,
    }
}

fn boot_source_override_is_active(boot_source_override: &BootSourceOverride) -> bool {
    boot_source_override.duration != Some(BootSourceOverrideEnabled::Disabled)
        && !matches!(boot_source_override.target.as_deref(), None | Some("None"))
}

impl LibvirtBackend {
    async fn observe_power_state(&self) -> Option<PowerState> {
        match self.virsh().execute(VirshCommand::DomainState).await {
            Ok(output) => match String::from_utf8_lossy(&output.stdout).trim() {
                "running" | "idle" | "blocked" | "paused" | "in shutdown" | "pmsuspended" => {
                    Some(PowerState::On)
                }
                "shut off" | "crashed" => Some(PowerState::Off),
                state => {
                    tracing::warn!(domain = %self.config.domain, state, "unrecognized libvirt domain power state");
                    None
                }
            },
            Err(error) => {
                tracing::warn!(
                    domain = %self.config.domain,
                    error = ?error,
                    "could not read libvirt domain power state",
                );
                None
            }
        }
    }

    fn publish_power_state(&self, state: PowerState) {
        self.power_state
            .write()
            .expect("power state lock poisoned")
            .state = state;
        if let Some(system_state) = self.system_state.as_ref().and_then(Weak::upgrade) {
            system_state.set_power_state(state);
        }
    }

    async fn refresh_power_state(&mut self) {
        if let Some(observed) = self.observe_power_state().await {
            // Synthetic Off during a cycle is not an observed edge. Initial On
            // seeds state without inventing a boot for a restored BFB task.
            let boot = if observed == PowerState::On {
                self.boot_pending.take().or_else(|| {
                    (self.last_observed_power == Some(PowerState::Off)).then_some(BootKind::Cold)
                })
            } else {
                None
            };
            self.last_observed_power = Some(observed);
            self.publish_power_state(observed);
            self.initialized.send_replace(true);
            if let Some(boot) = boot {
                let used_saved_boot_configuration = matches!(boot, BootKind::Cold);
                if let Some(state) = self.bmc_state.upgrade() {
                    state.on_event(&BmcEvent::PowerOn);
                    // Domain On is the standalone backend's boot-completion
                    // inference, as for one-time boot-policy restoration.
                    state.on_boot_completed(used_saved_boot_configuration);
                }
                // Publish this boot before yielding to XML cleanup. A later
                // upload admitted during cleanup must wait for its own boot.
                if used_saved_boot_configuration
                    && let Err(error) = self.restore_boot_after_start().await
                {
                    tracing::error!(domain = %self.config.domain, %error, "could not restore persistent boot order");
                }
            }
        }
    }

    async fn send_power_command(
        &mut self,
        reset_type: ResourceResetType,
        boot_order: SessionBootOrder,
    ) -> Result<(), ActionError> {
        use ResourceResetType::*;
        // Natively, only a cold start loads the saved domain XML. Reboot and reset
        // keep the running domain's boot configuration, unless the connection
        // recreates the guest from its persistent definition on restart too.
        let restart_is_cold = self.config.restart_loads_persistent_definition;
        if boot_order == SessionBootOrder::Apply
            && (matches!(reset_type, On | ForceOn | PowerCycle | FullPowerCycle)
                || (restart_is_cold && matches!(reset_type, GracefulRestart | ForceRestart)))
        {
            self.reapply_effective_boot_order().await?;
        }
        for command in VirshCommand::power(reset_type)? {
            let boot = match command {
                // A Keep command boots the configuration its session prepared,
                // not the BMC's, so it does not consume a one-time override.
                VirshCommand::Start | VirshCommand::Reset | VirshCommand::Reboot
                    if boot_order == SessionBootOrder::Keep =>
                {
                    Some(BootKind::Warm)
                }
                VirshCommand::Start => Some(BootKind::Cold),
                VirshCommand::Reset | VirshCommand::Reboot if restart_is_cold => {
                    Some(BootKind::Cold)
                }
                VirshCommand::Reset | VirshCommand::Reboot => Some(BootKind::Warm),
                _ => None,
            };
            if boot.is_some()
                && boot_order == SessionBootOrder::Apply
                && self.config.reinsert_virtual_media_on_start
            {
                self.reinsert_virtual_media().await?;
            }
            self.virsh()
                .execute(command)
                .await
                .map_err(ActionError::Internal)?;
            // The boot happened even if later boot-policy cleanup fails.
            // Only confirmed On consumes this marker and publishes lifecycle.
            if boot.is_some() {
                self.boot_pending = boot;
            }
        }
        Ok(())
    }

    /// Applies each inserted HTTP(S) medium again, in drive order, so the connection fetches it
    /// from its URL for the boot that follows; see [`Config::reinsert_virtual_media_on_start`].
    async fn reinsert_virtual_media(&self) -> Result<(), ActionError> {
        let Some(state) = self.system_state.as_ref().and_then(Weak::upgrade) else {
            return Ok(());
        };
        let Some(media) = state
            .controlled_system()
            .and_then(SingleSystemState::virtual_media)
        else {
            return Ok(());
        };
        let lifecycle = MediaLifecycle::new(self.virsh(), &self.config.virtual_media_targets);
        for device_id in media.device_ids() {
            // A drive that is locked has a change queued behind this command, which applies
            // its own contents.
            let Some(guard) = media.drive(device_id).and_then(|drive| drive.try_lock()) else {
                continue;
            };
            let contents = guard.contents();
            if !is_url_medium(&contents) {
                continue;
            }
            let Err(error) = lifecycle.apply(device_id, &contents).await else {
                continue;
            };
            tracing::warn!(domain = %self.config.domain, device = device_id, %error, "could not fetch virtual media again; ejecting it");
            // The connection may still hold the copy it fetched before.
            lifecycle
                .apply(device_id, &VirtualMediaContents::Empty)
                .await?;
            guard.clear();
        }
        Ok(())
    }

    async fn execute_power_command(
        &mut self,
        reset_type: ResourceResetType,
        boot_order: SessionBootOrder,
    ) -> Result<(), ActionError> {
        if matches!(reset_type, ResourceResetType::PowerCycle) {
            self.power_state
                .write()
                .expect("power state lock poisoned")
                .cycling = true;
            self.publish_power_state(PowerState::Off);
        }
        let result = self.send_power_command(reset_type, boot_order).await;
        match &result {
            Ok(()) => {
                if let Some(state) = self.bmc_state.upgrade() {
                    state.record_power_command_completed(reset_type);
                }
            }
            Err(error) => {
                tracing::error!(domain = %self.config.domain, ?reset_type, %error, "libvirt power command failed");
            }
        }
        self.refresh_power_state().await;
        self.power_state
            .write()
            .expect("power state lock poisoned")
            .cycling = false;
        result
    }

    async fn session_request(&mut self, request: SessionRequest) {
        match request {
            SessionRequest::Virsh { arguments, reply } => {
                reply
                    .send(self.virsh().execute_arguments(&arguments).await)
                    .ok();
            }
            SessionRequest::PowerState { reply } => {
                reply.send(self.observe_power_state().await).ok();
            }
            SessionRequest::Power {
                reset_type,
                boot_order,
                reply,
            } => {
                reply
                    .send(self.execute_power_command(reset_type, boot_order).await)
                    .ok();
            }
        }
    }

    async fn refresh(&mut self) {
        let Some(system_state) = self.system_state.as_ref().and_then(Weak::upgrade) else {
            tracing::error!(
                domain = %self.config.domain,
                "libvirt backend is not bound to BMC mock state",
            );
            return;
        };
        let Some(controlled_system) = system_state.controlled_system() else {
            tracing::error!(
                domain = %self.config.domain,
                "BMC mock state has no controlled ComputerSystem",
            );
            return;
        };
        if let Err(error) = self
            .reconcile_state(AppliedState::from(controlled_system))
            .await
        {
            tracing::error!(
                domain = %self.config.domain,
                error = %error,
                "could not reconcile libvirt domain with BMC mock state",
            );
        }
    }
}

impl ActorCallbacks<LibvirtMessage> for LibvirtBackend {
    async fn message(
        &mut self,
        mailbox: &ActorMailbox<LibvirtMessage>,
        message: LibvirtMessage,
    ) -> ActorResult {
        match message {
            LibvirtMessage::SetVirtualMedia { update, reply } => {
                let media = MediaLifecycle::new(self.virsh(), &self.config.virtual_media_targets);
                let result = media.apply(&update.device_id, &update.contents).await;
                match &result {
                    Ok(()) => update.commit(),
                    // The drive reported the contents when the change was queued.
                    Err(error) if self.config.virtual_media_returns_when_queued => {
                        tracing::warn!(device = %update.device_id, %error, "queued virtual media change failed");
                        // A failed insert can leave the previous image attached. Do not
                        // report an empty drive until the backend confirms the eject.
                        if matches!(update.contents, VirtualMediaContents::Inserted { .. }) {
                            match media
                                .apply(&update.device_id, &VirtualMediaContents::Empty)
                                .await
                            {
                                Ok(()) => update.fail(),
                                Err(error) => tracing::warn!(
                                    device = %update.device_id, %error,
                                    "could not eject previous virtual media after failed insert"
                                ),
                            }
                        }
                    }
                    Err(_) => {}
                }
                // Publication belongs to the actor even if the HTTP caller has gone away.
                reply.send(result).ok();
                ActorResult::Noop
            }
            LibvirtMessage::ResetBmcToDefaults { update, reply } => {
                // The reset changes only BMC state, which is saved with the domain's. A
                // libvirt-backed BMC serves no DHCP, so there is no recovery to admit.
                let result = update.commit().await.map(drop);
                if result.is_ok() {
                    self.persist(mailbox);
                }
                reply.send(result).ok();
                ActorResult::Noop
            }
            LibvirtMessage::Stop(reply) => {
                reply.send(self.save_state()).ok();
                ActorResult::Stop
            }
            LibvirtMessage::PersistState => {
                self.persistence_retry = None;
                self.persist(mailbox);
                ActorResult::Noop
            }

            LibvirtMessage::PollPower => {
                self.refresh_power_state().await;
                mailbox
                    .send_at(
                        (Instant::now() + POWER_POLL_INTERVAL).into(),
                        LibvirtMessage::PollPower,
                    )
                    .expect("running actor mailbox must be open");
                ActorResult::Noop
            }
            LibvirtMessage::SendPowerCommand { reset_type } => {
                // Failures are logged; a Redfish caller observes the published state.
                self.execute_power_command(reset_type, SessionBootOrder::Apply)
                    .await
                    .ok();
                ActorResult::Noop
            }
            LibvirtMessage::Session { reply } => {
                // One queued request: the session's `&mut self` requests allow at
                // most one outstanding, plus one sent after a cancelled request.
                let (requests, mut received) = mpsc::channel(1);
                if reply.send(LibvirtSession { requests }).is_ok() {
                    while let Some(request) = received.recv().await {
                        self.session_request(request).await;
                    }
                }
                self.refresh_power_state().await;
                ActorResult::Noop
            }
            LibvirtMessage::Refresh => {
                // Clear before reading state so changes during reconciliation queue another refresh.
                self.refresh_pending.store(false, Ordering::SeqCst);
                self.persist(mailbox);
                self.refresh().await;
                self.refresh_power_state().await;
                ActorResult::Noop
            }
        }
    }
}

impl LibvirtCallbacks {
    /// Lets the backend serve an AC power cycle ([`DeviceEffect::AuxPowerCycle`]).
    ///
    /// A libvirt domain is one machine, so the backend alone cannot reach the DPUs
    /// that share the compute tray's power. `cycle` is the embedding application's
    /// way to them: the backend forces its own domain off first, then awaits
    /// `cycle`, which must return only once every other device in the tray is
    /// powered off, or an error if it could not do that. The BMC reports success
    /// to its client only when `cycle` does. Without it the backend rejects the
    /// effect, because powering off the domain alone is not an AC power cycle.
    ///
    /// The backend holds a [`LibvirtSession`] from the forced power-off until
    /// `cycle` returns, so a power command that arrives during the cycle queues
    /// behind it and the domain is still off when the cycle reports success.
    /// `cycle` therefore must not await an operation of this backend, such as a
    /// Redfish request to this BMC. It has 45 seconds: after that the backend
    /// drops the future and the effect fails with [`ActionError::Internal`].
    /// Clients repeat a failed AC power cycle, so `cycle` should be safe to run
    /// again.
    #[must_use]
    pub fn with_tray_power_cycle<F, Fut>(mut self, cycle: F) -> Self
    where
        F: Fn() -> Fut + Send + Sync + 'static,
        Fut: Future<Output = Result<(), ActionError>> + Send + 'static,
    {
        self.tray_power = Some(TrayPower(Box::new(move || Box::pin(cycle()))));
        self
    }

    /// Opens a [`LibvirtSession`] once the backend's earlier operations have finished.
    pub async fn session(&self) -> Result<LibvirtSession, ActionError> {
        let (reply, response) = oneshot::channel();
        self.mailbox
            .send(LibvirtMessage::Session { reply })
            .map_err(|error| ActionError::Internal(error.into()))?;
        response
            .await
            .map_err(|error| ActionError::Internal(error.into()))
    }

    /// Flushes the latest BMC state and stops the actor after the application stops HTTP requests.
    /// The owner must still join its supervised task. A failed final save is returned to the owner.
    pub async fn finish(&self) -> eyre::Result<()> {
        let (reply, result) = oneshot::channel();
        self.mailbox.send(LibvirtMessage::Stop(reply))?;
        result.await??;
        Ok(())
    }
}

impl Callbacks for LibvirtCallbacks {
    async fn set_virtual_media(&self, update: VirtualMediaUpdate) -> Result<(), ActionError> {
        let (reply, response) = oneshot::channel();
        if self.virtual_media_returns_when_queued {
            update.publish_pending();
            self.mailbox
                .send(LibvirtMessage::SetVirtualMedia { update, reply })
                .map_err(|error| ActionError::Internal(error.into()))?;
            drop(response);
            return Ok(());
        }
        self.mailbox
            .send(LibvirtMessage::SetVirtualMedia { update, reply })
            .map_err(|error| ActionError::Internal(error.into()))?;
        response
            .await
            .map_err(|error| ActionError::Internal(error.into()))?
    }

    async fn computer_system_reset(
        &self,
        reset_type: ResourceResetType,
    ) -> Result<(), ActionError> {
        {
            let mut initialized = self.initialized.clone();
            drop(
                tokio::time::timeout(INITIALIZATION_WAIT, initialized.wait_for(|ready| *ready))
                    .await
                    .map_err(|error| {
                        ActionError::Internal(
                            eyre::Report::new(error).wrap_err(
                                "timed out waiting for the first libvirt power observation",
                            ),
                        )
                    })?
                    .map_err(|error| ActionError::Internal(error.into()))?,
            );
        }
        {
            let observation = self.power_state.read().expect("power state lock poisoned");
            if observation.cycling {
                return Err(ActionError::BadRequest(eyre::eyre!(
                    "libvirt backend is in the middle of power cycling"
                )));
            }
            validate_power_reset(observation.state, reset_type)?;
        }
        self.mailbox
            .send(LibvirtMessage::SendPowerCommand { reset_type })
            .map_err(|err| ActionError::Internal(err.into()))
    }

    /// A factory reset changes only BMC state. An AC power cycle is served only
    /// with [`LibvirtCallbacks::with_tray_power_cycle`].
    async fn device_effect(&self, effect: DeviceEffect) -> Result<(), ActionError> {
        let update = match effect {
            DeviceEffect::ResetBmcToDefaults(update) => update,
            DeviceEffect::AuxPowerCycle => {
                let Some(tray_power) = &self.tray_power else {
                    return Err(ActionError::BadRequest(eyre::eyre!(
                        "bmc-mock: backend does not support device effect {effect:?}"
                    )));
                };
                // The cycle applies whatever the power state is and leaves the
                // domain off; an unreadable state is treated as not off.
                let mut session = self.session().await?;
                if session.power_state().await? != Some(PowerState::Off) {
                    session
                        .power(ResourceResetType::ForceOff, SessionBootOrder::Keep)
                        .await?;
                }
                // The session stays open across the tray's cycle: a power command
                // sent meanwhile waits for it, so it cannot start the domain
                // before the cycle reports that the tray is off.
                let cycled = tokio::time::timeout(TRAY_POWER_CYCLE_TIMEOUT, (tray_power.0)()).await;
                drop(session);
                return cycled.map_err(|error| {
                    ActionError::Internal(
                        eyre::Report::new(error)
                            .wrap_err("timed out waiting for the tray power cycle"),
                    )
                })?;
            }
        };
        let (reply, response) = oneshot::channel();
        self.mailbox
            .send(LibvirtMessage::ResetBmcToDefaults { update, reply })
            .map_err(|error| ActionError::Internal(error.into()))?;
        response
            .await
            .map_err(|error| ActionError::Internal(error.into()))?
    }

    fn state_refresh_indication(&self) {
        if !self.refresh_pending.swap(true, Ordering::SeqCst)
            && let Err(error) = self.mailbox.send(LibvirtMessage::Refresh)
        {
            self.refresh_pending.store(false, Ordering::SeqCst);
            tracing::warn!(%error, "could not notify libvirt actor of changed BMC state");
        }
    }
}

// Do not generate executable stub scripts in tests. A parallel test can fork while
// another thread holds a script open for writing; inherited descriptors can race
// with exec and cause ETXTBSY (Text file busy) or other unexpected failures.
#[cfg(test)]
mod tests;
