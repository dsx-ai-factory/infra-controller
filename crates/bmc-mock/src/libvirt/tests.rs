// SPDX-FileCopyrightText: Copyright (c) 2026 NVIDIA CORPORATION & AFFILIATES. All rights reserved.
// SPDX-License-Identifier: Apache-2.0

use std::io::Write;

use axum::Router;
use axum::body::Body;
use axum::http::{Request, StatusCode};
use futures::FutureExt;
use tower::ServiceExt;

use super::*;
use crate::test_support::host_info;
use crate::{HardwareType, MachineRouterOptions};

struct TestDomain {
    router: Router,
    state: Arc<BmcState<LibvirtCallbacks>>,
    callbacks: Arc<LibvirtCallbacks>,
}

fn unstarted() -> (TestDomain, LibvirtActor) {
    let stop = CancellationToken::new();
    let (actor, callbacks) = LibvirtActor::new(
        Config {
            state_file: None,
            virsh_path: PathBuf::from("unused"),
            uri: "test:///default".into(),
            domain: "test-domain".into(),
            virtual_media_targets: Default::default(),
            restart_loads_persistent_definition: false,
            virtual_media_timeout: None,
            virtual_media_returns_when_queued: false,
            reinsert_virtual_media_on_start: false,
        },
        stop.drop_guard(),
    );
    let callbacks = Arc::new(callbacks);
    let (router, state) = crate::machine_router(
        &host_info(HardwareType::GenericAmi),
        callbacks.clone(),
        "test".into(),
        false,
        MachineRouterOptions::default(),
    );
    (
        TestDomain {
            router,
            state: Arc::new(state),
            callbacks,
        },
        actor,
    )
}

#[tokio::test]
async fn libvirt_initialization_exit_releases_waiting_power_requests() {
    let (domain, actor) = unstarted();
    let mut request = Box::pin(
        domain
            .callbacks
            .computer_system_reset(ResourceResetType::ForceRestart),
    );
    assert!(request.as_mut().now_or_never().is_none());
    drop(actor);
    assert!(matches!(
        tokio::time::timeout(Duration::from_secs(2), request)
            .await
            .unwrap(),
        Err(ActionError::Internal(_))
    ));
}

#[tokio::test(start_paused = true)]
async fn libvirt_unready_power_request_times_out_without_a_late_reset() {
    // Hold the readiness seam without starting virsh. Advancing Tokio time
    // must not race an external process or its own command deadline.
    let (domain, actor) = unstarted();
    let system = domain.state.system_state.primary_system_odata_id().unwrap();
    let mut request = Box::pin(
        domain.router.clone().oneshot(
            Request::post(format!("{system}/Actions/ComputerSystem.Reset"))
                .header("content-type", "application/json")
                .body(Body::from(r#"{"ResetType":"ForceRestart"}"#))
                .unwrap(),
        ),
    );
    assert!(request.as_mut().now_or_never().is_none());
    tokio::time::advance(Duration::from_secs(40) - Duration::from_millis(1)).await;
    assert!(request.as_mut().now_or_never().is_none());
    tokio::time::advance(Duration::from_millis(1)).await;
    let response = request
        .now_or_never()
        .expect("power request did not finish at its readiness deadline")
        .unwrap();
    assert_eq!(response.status(), StatusCode::INTERNAL_SERVER_ERROR);

    actor.power_state.write().unwrap().state = PowerState::On;
    actor.initialized.send_replace(true);
    domain
        .callbacks
        .computer_system_reset(ResourceResetType::GracefulRestart)
        .await
        .unwrap();

    struct PowerCommands(tokio::sync::mpsc::UnboundedSender<ResourceResetType>);
    impl ActorCallbacks<LibvirtMessage> for PowerCommands {
        async fn message(
            &mut self,
            _mailbox: &ActorMailbox<LibvirtMessage>,
            message: LibvirtMessage,
        ) -> ActorResult {
            match message {
                LibvirtMessage::SendPowerCommand { reset_type } => {
                    self.0.send(reset_type).unwrap();
                }
                LibvirtMessage::Stop(reply) => {
                    reply.send(Ok(())).unwrap();
                    return ActorResult::Stop;
                }
                _ => {}
            }
            ActorResult::Noop
        }
    }
    let (stop, stopped) = oneshot::channel();
    actor.mailbox.send(LibvirtMessage::Stop(stop)).unwrap();
    let (commands, mut received) = tokio::sync::mpsc::unbounded_channel();
    actor.actor.run(PowerCommands(commands)).await;
    stopped.await.unwrap().unwrap();
    let mut observed = Vec::new();
    while let Ok(command) = received.try_recv() {
        observed.push(command);
    }
    assert_eq!(observed, [ResourceResetType::GracefulRestart]);
}

#[tokio::test]
async fn libvirt_manager_reset_to_defaults_restores_and_saves_factory_accounts() {
    let (domain, actor) = unstarted();
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("bmc-state.json");
    // Run the real backend without virsh: the reset touches only BMC state.
    let backend = LibvirtBackend {
        persistence: Some(StateFile::load(path.clone(), &domain.state).unwrap()),
        persistence_retry: None,
        config: actor.config,
        restore_boot_after_power_on: false,
        system_state: None,
        bmc_state: Arc::downgrade(&domain.state),
        last_observed_power: None,
        boot_pending: None,
        initialized: actor.initialized,
        applied_state: AppliedState::default(),
        refresh_pending: actor.refresh_pending,
        power_state: actor.power_state,
    };
    let running = tokio::spawn(actor.actor.run(backend));

    let accounts = &domain.state.account_service_state;
    let factory_accounts = accounts.accounts();
    let account_id = serde_json::to_value(domain.state.persisted()).unwrap()["accounts"][0]["id"]
        .as_str()
        .unwrap()
        .to_owned();
    assert!(
        accounts
            .update_password(&account_id, "rotated")
            .await
            .unwrap()
    );
    assert_ne!(accounts.accounts(), factory_accounts);

    let manager = domain.state.manager.primary_odata_id().unwrap();
    let response = domain
        .router
        .clone()
        .oneshot(
            Request::post(format!("{manager}/Actions/Manager.ResetToDefaults"))
                .header("content-type", "application/json")
                .body(Body::from(r#"{"ResetType":"ResetAll"}"#))
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(response.status(), StatusCode::OK);
    assert_eq!(accounts.accounts(), factory_accounts);
    assert_eq!(domain.state.factory_reset_generation(), 1);
    let saved: serde_json::Value = serde_json::from_slice(&std::fs::read(&path).unwrap()).unwrap();
    assert_eq!(
        saved,
        serde_json::to_value(domain.state.persisted()).unwrap(),
        "the reset state is saved before the action reports success"
    );

    let (stop, stopped) = oneshot::channel();
    actor.mailbox.send(LibvirtMessage::Stop(stop)).unwrap();
    stopped.await.unwrap().unwrap();
    running.await.unwrap();
}

#[tokio::test]
async fn hpe_integrated_event_log_records_only_successful_backend_commands() {
    const ENTRIES: &str = "/redfish/v1/Managers/1/LogServices/IEL/Entries";

    async fn entry_count(router: &Router) -> u64 {
        let response = router
            .clone()
            .oneshot(Request::get(ENTRIES).body(Body::empty()).unwrap())
            .await
            .unwrap();
        let body = axum::body::to_bytes(response.into_body(), usize::MAX)
            .await
            .unwrap();
        serde_json::from_slice::<serde_json::Value>(&body).unwrap()["Members@odata.count"]
            .as_u64()
            .unwrap()
    }

    async fn wait_for(path: &std::path::Path) {
        tokio::time::timeout(Duration::from_secs(5), async {
            while !path.exists() {
                tokio::time::sleep(Duration::from_millis(10)).await;
            }
        })
        .await
        .expect("backend command did not reach its checkpoint");
    }

    for (label, exit_code) in [("success", 0), ("failure", 1)] {
        let directory = tempfile::tempdir().unwrap();
        let path = directory.path();
        std::fs::write(path.join("exit-code"), exit_code.to_string()).unwrap();
        // The reset blocks until released, so the test can observe the log
        // while the command is in flight.
        let virsh =
            PathBuf::from(env!("CARGO_MANIFEST_DIR")).join("src/libvirt/testdata/fake-virsh");
        let stop = CancellationToken::new();
        let (actor, callbacks) = LibvirtActor::new(
            Config {
                state_file: None,
                virsh_path: virsh,
                uri: format!("test://{}", path.display()),
                domain: "test-domain".into(),
                virtual_media_targets: Default::default(),
                restart_loads_persistent_definition: false,
                virtual_media_timeout: None,
                virtual_media_returns_when_queued: false,
                reinsert_virtual_media_on_start: false,
            },
            stop.clone().drop_guard(),
        );
        let callbacks = Arc::new(callbacks);
        let (router, state) = crate::machine_router(
            &host_info(HardwareType::HpeProliantDl380aGen11),
            callbacks.clone(),
            "test".into(),
            false,
            MachineRouterOptions::default(),
        );
        let state = Arc::new(state);
        let mut tasks = JoinSet::new();
        actor.run(&state, &mut tasks, stop.clone()).await.unwrap();
        let system = state.system_state.primary_system_odata_id().unwrap();
        let response = router
            .clone()
            .oneshot(
                Request::post(format!("{system}/Actions/ComputerSystem.Reset"))
                    .header("content-type", "application/json")
                    .body(Body::from(r#"{"ResetType":"ForceRestart"}"#))
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(
            response.status(),
            StatusCode::OK,
            "{label}: request accepted"
        );
        wait_for(&path.join("started")).await;
        assert_eq!(
            entry_count(&router).await,
            0,
            "{label}: an accepted command that has not completed is not logged"
        );
        std::fs::write(path.join("release"), "").unwrap();
        // The actor observes power after it has handled the command's result.
        wait_for(&path.join("observed-after")).await;
        assert_eq!(
            entry_count(&router).await,
            u64::from(exit_code == 0),
            "{label}: only a successful backend command is logged"
        );
        stop.cancel();
        tasks.shutdown().await;
    }
}

/// A started backend driven by the checked-in virsh stub. Each reset exits with
/// `exit_code` as soon as it starts.
struct StubDomain {
    directory: tempfile::TempDir,
    router: Router,
    state: Arc<BmcState<LibvirtCallbacks>>,
    callbacks: Arc<LibvirtCallbacks>,
    stop: CancellationToken,
    tasks: JoinSet<()>,
}

impl StubDomain {
    async fn start(restart_loads_persistent_definition: bool, exit_code: i32) -> Self {
        Self::start_with(
            restart_loads_persistent_definition,
            exit_code,
            |callbacks, _| callbacks,
        )
        .await
    }

    async fn start_with(
        restart_loads_persistent_definition: bool,
        exit_code: i32,
        configure: impl FnOnce(LibvirtCallbacks, &std::path::Path) -> LibvirtCallbacks,
    ) -> Self {
        let directory = tempfile::tempdir().unwrap();
        std::fs::write(directory.path().join("exit-code"), exit_code.to_string()).unwrap();
        std::fs::write(directory.path().join("release"), "").unwrap();
        let stop = CancellationToken::new();
        let (actor, callbacks) = LibvirtActor::new(
            Config {
                state_file: None,
                virsh_path: PathBuf::from(env!("CARGO_MANIFEST_DIR"))
                    .join("src/libvirt/testdata/fake-virsh"),
                uri: format!("test://{}", directory.path().display()),
                domain: "test-domain".into(),
                virtual_media_targets: Default::default(),
                restart_loads_persistent_definition,
                virtual_media_timeout: None,
                virtual_media_returns_when_queued: false,
                reinsert_virtual_media_on_start: false,
            },
            stop.clone().drop_guard(),
        );
        let callbacks = Arc::new(configure(callbacks, directory.path()));
        let (router, state) = crate::machine_router(
            &host_info(HardwareType::GenericAmi),
            callbacks.clone(),
            "test".into(),
            false,
            MachineRouterOptions::default(),
        );
        let state = Arc::new(state);
        let mut tasks = JoinSet::new();
        actor.run(&state, &mut tasks, stop.clone()).await.unwrap();
        Self {
            directory,
            router,
            state,
            callbacks,
            stop,
            tasks,
        }
    }

    fn log(&self) -> Vec<String> {
        std::fs::read_to_string(self.directory.path().join("log"))
            .unwrap_or_default()
            .lines()
            .map(str::to_owned)
            .collect()
    }

    async fn request(
        &self,
        method: &str,
        path: &str,
        body: &str,
    ) -> (StatusCode, serde_json::Value) {
        let response = self
            .router
            .clone()
            .oneshot(
                Request::builder()
                    .method(method)
                    .uri(path)
                    .header("content-type", "application/json")
                    .body(Body::from(body.to_owned()))
                    .unwrap(),
            )
            .await
            .unwrap();
        let status = response.status();
        let body = axum::body::to_bytes(response.into_body(), usize::MAX)
            .await
            .unwrap();
        (
            status,
            serde_json::from_slice(&body).unwrap_or(serde_json::Value::Null),
        )
    }

    async fn stop(mut self) {
        self.stop.cancel();
        self.tasks.shutdown().await;
    }
}

#[tokio::test]
async fn libvirt_session_runs_its_requests_before_queued_backend_work() {
    let domain = StubDomain::start(false, 0).await;
    let system = domain.state.system_state.primary_system_odata_id().unwrap();
    let mut session = domain.callbacks.session().await.unwrap();
    let output = session.virsh(["domstate", "test-domain"]).await.unwrap();
    assert_eq!(String::from_utf8_lossy(&output.stdout).trim(), "running");
    assert_eq!(session.power_state().await.unwrap(), Some(PowerState::On));

    // A Redfish reset is accepted, then waits for the session to end.
    let (status, _) = domain
        .request(
            "POST",
            &format!("{system}/Actions/ComputerSystem.Reset"),
            r#"{"ResetType":"ForceRestart"}"#,
        )
        .await;
    assert_eq!(status, StatusCode::OK);
    session.virsh(["domstate", "test-domain"]).await.unwrap();
    assert!(
        !domain.log().iter().any(|line| line == "reset test-domain"),
        "queued backend work does not run during a session"
    );
    drop(session);
    tokio::time::timeout(Duration::from_secs(5), async {
        while !domain.log().iter().any(|line| line == "reset test-domain") {
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
    })
    .await
    .expect("the queued reset runs after the session ends");
    domain.stop().await;
}

#[tokio::test]
async fn libvirt_session_reports_power_command_and_virsh_failures() {
    let domain = StubDomain::start(false, 1).await;
    let mut session = domain.callbacks.session().await.unwrap();
    assert!(matches!(
        session
            .power(ResourceResetType::ForceRestart, SessionBootOrder::Apply)
            .await,
        Err(ActionError::Internal(_))
    ));
    assert!(matches!(
        session.virsh(["reset", "test-domain"]).await,
        Err(ActionError::Internal(_))
    ));
    drop(session);
    domain.stop().await;
}

#[tokio::test]
async fn restart_consumes_a_one_time_override_only_when_it_loads_the_saved_definition() {
    for restart_loads_persistent_definition in [false, true] {
        let domain = StubDomain::start(restart_loads_persistent_definition, 0).await;
        let system = domain.state.system_state.primary_system_odata_id().unwrap();
        let (status, _) = domain
            .request(
                "PATCH",
                &system,
                r#"{"Boot":{"BootSourceOverrideEnabled":"Once","BootSourceOverrideTarget":"Pxe"}}"#,
            )
            .await;
        assert!(status.is_success(), "{status}");
        let mut session = domain.callbacks.session().await.unwrap();
        let before = domain.log().len();
        session
            .power(ResourceResetType::ForceRestart, SessionBootOrder::Apply)
            .await
            .unwrap();
        drop(session);
        let restart = domain.log()[before..].to_vec();
        let reset = restart
            .iter()
            .position(|line| line == "reset test-domain")
            .expect("the restart ran");
        assert_eq!(
            restart[..reset]
                .iter()
                .any(|line| line.starts_with("define")),
            restart_loads_persistent_definition,
            "the override is applied before the restart only when the restart loads it: {restart:?}"
        );
        let (_, body) = domain.request("GET", &system, "").await;
        assert_eq!(
            body["Boot"]["BootSourceOverrideEnabled"],
            if restart_loads_persistent_definition {
                "Disabled"
            } else {
                "Once"
            },
            "a warm restart keeps the override for the next cold start"
        );
        domain.stop().await;
    }
}

#[tokio::test]
async fn session_power_can_keep_the_boot_configuration_it_prepared() {
    let domain = StubDomain::start(true, 0).await;
    let system = domain.state.system_state.primary_system_odata_id().unwrap();
    let (status, _) = domain
        .request(
            "PATCH",
            &system,
            r#"{"Boot":{"BootSourceOverrideEnabled":"Once","BootSourceOverrideTarget":"Pxe"}}"#,
        )
        .await;
    assert!(status.is_success(), "{status}");
    let mut session = domain.callbacks.session().await.unwrap();
    let before = domain.log().len();
    session
        .power(ResourceResetType::ForceRestart, SessionBootOrder::Keep)
        .await
        .unwrap();
    drop(session);
    let restart = domain.log()[before..].to_vec();
    assert!(
        restart.iter().any(|line| line == "reset test-domain"),
        "{restart:?}"
    );
    assert!(
        !restart.iter().any(|line| line.starts_with("define")),
        "the session's boot configuration is not replaced: {restart:?}"
    );
    let (_, body) = domain.request("GET", &system, "").await;
    assert_eq!(
        body["Boot"]["BootSourceOverrideEnabled"], "Once",
        "a boot that did not use the BMC's boot configuration leaves its one-time override pending"
    );
    domain.stop().await;
}

#[tokio::test]
async fn aux_power_cycle_is_rejected_without_a_tray_power_cycle() {
    let domain = StubDomain::start(false, 0).await;
    assert!(matches!(
        domain
            .callbacks
            .device_effect(DeviceEffect::AuxPowerCycle)
            .await,
        Err(ActionError::BadRequest(_))
    ));
    assert!(
        !domain
            .log()
            .iter()
            .any(|line| line == "destroy test-domain"),
        "a rejected AC power cycle leaves the domain alone"
    );
    domain.stop().await;
}

#[tokio::test]
async fn aux_power_cycle_forces_the_domain_off_before_the_tray_power_cycle() {
    // What the virsh log held each time the tray power cycle ran.
    let cycles = Arc::new(std::sync::Mutex::new(Vec::new()));
    let seen = cycles.clone();
    let domain = StubDomain::start_with(false, 0, move |callbacks, directory| {
        let log = directory.join("log");
        callbacks.with_tray_power_cycle(move || {
            let seen = seen.clone();
            let log = log.clone();
            async move {
                let log = std::fs::read_to_string(log).unwrap_or_default();
                seen.lock().unwrap().push(log);
                Ok(())
            }
        })
    })
    .await;
    domain
        .callbacks
        .device_effect(DeviceEffect::AuxPowerCycle)
        .await
        .unwrap();
    // The stub domain always reports `running`, so the backend forces it off.
    assert_eq!(
        domain
            .log()
            .iter()
            .filter(|line| *line == "destroy test-domain")
            .count(),
        1
    );
    {
        let cycles = cycles.lock().unwrap();
        assert_eq!(cycles.len(), 1);
        assert!(
            cycles[0].lines().any(|line| line == "destroy test-domain"),
            "the domain is forced off before the rest of the tray"
        );
    }
    domain.stop().await;
}

#[tokio::test]
async fn aux_power_cycle_holds_power_commands_until_the_tray_power_cycle_returns() {
    // The tray's cycle writes this line to the virsh log when it returns, so the
    // order of that and the queued reset is read from one file.
    const TRAY_POWER_CYCLE_RETURNED: &str = "tray power cycle returned";
    let entered = Arc::new(tokio::sync::Notify::new());
    let release = Arc::new(tokio::sync::Notify::new());
    let (cycle_entered, cycle_release) = (entered.clone(), release.clone());
    let domain = StubDomain::start_with(false, 0, move |callbacks, directory| {
        let log = directory.join("log");
        callbacks.with_tray_power_cycle(move || {
            let (entered, release) = (cycle_entered.clone(), cycle_release.clone());
            let log = log.clone();
            async move {
                entered.notify_one();
                release.notified().await;
                let mut log = std::fs::OpenOptions::new()
                    .append(true)
                    .open(log)
                    .map_err(|error| ActionError::Internal(error.into()))?;
                writeln!(log, "{TRAY_POWER_CYCLE_RETURNED}")
                    .map_err(|error| ActionError::Internal(error.into()))
            }
        })
    })
    .await;
    let system = domain.state.system_state.primary_system_odata_id().unwrap();
    let mut cycle = Box::pin(domain.callbacks.device_effect(DeviceEffect::AuxPowerCycle));
    tokio::select! {
        () = entered.notified() => {}
        result = &mut cycle => panic!("the cycle finished before the tray's did: {result:?}"),
    }

    // A Redfish reset sent during the cycle is accepted, then waits for it.
    let (status, _) = domain
        .request(
            "POST",
            &format!("{system}/Actions/ComputerSystem.Reset"),
            r#"{"ResetType":"ForceRestart"}"#,
        )
        .await;
    assert_eq!(status, StatusCode::OK);
    // A reset the backend were free to run would reach the log about now. This
    // wait only gives such a reset the time to show up: with the session held
    // nothing happens during it, so it cannot fail a correct ordering.
    let early_reset = async {
        while !domain.log().iter().any(|line| line == "reset test-domain") {
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
    };
    tokio::select! {
        () = early_reset => panic!("a power command ran during the tray power cycle"),
        () = tokio::time::sleep(Duration::from_millis(250)) => {}
        result = &mut cycle => panic!("the cycle finished before the tray's did: {result:?}"),
    }

    release.notify_one();
    cycle.await.unwrap();
    // The backend takes its work in order, so a session opened now starts only
    // after the queued reset has run to its end.
    drop(domain.callbacks.session().await.unwrap());
    let log = domain.log();
    let returned = log
        .iter()
        .position(|line| line == TRAY_POWER_CYCLE_RETURNED)
        .expect("the tray power cycle returned");
    let reset = log
        .iter()
        .position(|line| line == "reset test-domain")
        .expect("the queued reset ran after the cycle");
    assert!(
        returned < reset,
        "the queued reset runs only after the tray power cycle returns: {log:?}"
    );
    domain.stop().await;
}

#[tokio::test]
async fn aux_power_cycle_gives_up_on_a_stalled_tray_power_cycle() {
    let entered = Arc::new(tokio::sync::Notify::new());
    let cycle_entered = entered.clone();
    let domain = StubDomain::start_with(false, 0, move |callbacks, _| {
        callbacks.with_tray_power_cycle(move || {
            let entered = cycle_entered.clone();
            async move {
                entered.notify_one();
                std::future::pending().await
            }
        })
    })
    .await;
    let mut cycle = Box::pin(domain.callbacks.device_effect(DeviceEffect::AuxPowerCycle));
    // Reach the tray's cycle on the real clock: the forced power-off runs virsh,
    // and advancing Tokio time must not race that process or its deadline.
    tokio::select! {
        () = entered.notified() => {}
        result = &mut cycle => panic!("the cycle finished before the tray's did: {result:?}"),
    }
    // The deadline started on the real clock, some time before the pause, so
    // only "past the whole timeout" is a point this test can name exactly.
    tokio::time::pause();
    tokio::time::advance(TRAY_POWER_CYCLE_TIMEOUT + Duration::from_secs(1)).await;
    let result = cycle.await;
    tokio::time::resume();
    assert!(
        matches!(result, Err(ActionError::Internal(_))),
        "{result:?}"
    );
    domain.stop().await;
}

#[tokio::test]
async fn aux_power_cycle_reports_a_failed_tray_power_cycle() {
    let domain = StubDomain::start_with(false, 0, |callbacks, _| {
        callbacks.with_tray_power_cycle(|| async {
            Err(ActionError::Internal(eyre::eyre!(
                "DPU power is unreachable"
            )))
        })
    })
    .await;
    assert!(matches!(
        domain
            .callbacks
            .device_effect(DeviceEffect::AuxPowerCycle)
            .await,
        Err(ActionError::Internal(_))
    ));
    domain.stop().await;
}

#[test]
fn a_usb_cd_override_boots_the_virtual_media_cd_like_cd() {
    let devices = |duration, target: &str| {
        override_boot_devices(&BootSourceOverride {
            mode: Some("UEFI".to_owned()),
            duration: Some(duration),
            target: Some(target.to_owned()),
        })
        .map_err(|error| error.to_string())
    };
    for duration in [
        BootSourceOverrideEnabled::Once,
        BootSourceOverrideEnabled::Continuous,
    ] {
        assert_eq!(devices(duration, "UsbCd"), devices(duration, "Cd"));
        assert_eq!(
            devices(duration, "UsbCd"),
            Ok(Some(&["cdrom", "hd"][..])),
            "{duration:?}"
        );
    }
    assert_eq!(
        devices(BootSourceOverrideEnabled::Disabled, "UsbCd"),
        Ok(Some(&["hd"][..]))
    );
    assert!(devices(BootSourceOverrideEnabled::Once, "Floppy").is_err());
}

#[tokio::test]
async fn a_media_change_runs_under_the_virtual_media_deadline() {
    let directory = tempfile::tempdir().unwrap();
    std::fs::write(directory.path().join("hold-media"), "").unwrap();
    let path = PathBuf::from(env!("CARGO_MANIFEST_DIR")).join("src/libvirt/testdata/fake-virsh");
    let uri = format!("test://{}", directory.path().display());
    let virsh = Virsh {
        path: &path,
        uri: &uri,
        domain: "test-domain",
        media_timeout: Duration::from_millis(300),
    };
    let media = || VirshCommand::UpdateDevice {
        xml: device_xml::DeviceXml::virtual_media("Cd", "sdb", &crate::VirtualMediaContents::Empty)
            .unwrap(),
        configuration: commands::DeviceConfiguration::LiveAndPersistent,
    };
    assert_eq!(virsh.deadline(&media()), Duration::from_millis(300));
    assert_eq!(
        virsh.deadline(&VirshCommand::DomainState),
        VIRSH_COMMAND_TIMEOUT
    );

    let error = virsh.execute(media()).await.unwrap_err();
    assert!(
        error.to_string().contains("timed out after 300ms"),
        "{error:#}"
    );
    std::fs::remove_file(directory.path().join("hold-media")).unwrap();
    virsh.execute(media()).await.unwrap();
}

/// With `virtual_media_returns_when_queued`, `InsertMedia` answers while the import still runs,
/// as a BMC that attaches a remote image at once, and a change that then fails leaves the drive
/// empty.
#[tokio::test]
async fn a_queued_media_change_reports_at_once_and_clears_the_drive_when_it_fails() {
    let directory = tempfile::tempdir().unwrap();
    let path = directory.path();
    std::fs::write(path.join("exit-code"), "0").unwrap();
    std::fs::write(path.join("release"), "").unwrap();
    std::fs::write(path.join("hold-media"), "").unwrap();
    let stop = CancellationToken::new();
    let (actor, callbacks) = LibvirtActor::new(
        Config {
            state_file: None,
            virsh_path: PathBuf::from(env!("CARGO_MANIFEST_DIR"))
                .join("src/libvirt/testdata/fake-virsh"),
            uri: format!("test://{}", path.display()),
            domain: "test-domain".into(),
            virtual_media_targets: [("Cd".to_owned(), "sdb".to_owned())].into(),
            restart_loads_persistent_definition: false,
            virtual_media_timeout: None,
            virtual_media_returns_when_queued: true,
            reinsert_virtual_media_on_start: false,
        },
        stop.clone().drop_guard(),
    );
    let callbacks = Arc::new(callbacks);
    let (router, state) = crate::machine_router(
        &host_info(HardwareType::GenericAmi),
        callbacks.clone(),
        "test".into(),
        false,
        MachineRouterOptions {
            virtual_media_devices: Some(vec![crate::VirtualMediaDeviceConfig {
                id: "Cd".into(),
                name: "Virtual CD".into(),
                media_types: vec!["CD".into()],
            }]),
            ..Default::default()
        },
    );
    let state = Arc::new(state);
    let mut tasks = JoinSet::new();
    actor.run(&state, &mut tasks, stop.clone()).await.unwrap();
    let system = state.system_state.primary_system_odata_id().unwrap();
    let drive = format!("{system}/VirtualMedia/Cd");
    let insert = format!("{drive}/Actions/VirtualMedia.InsertMedia");
    let send = |method: &'static str, uri: String, body: &'static str| {
        let router = router.clone();
        async move {
            let response = router
                .oneshot(
                    Request::builder()
                        .method(method)
                        .uri(uri)
                        .header("content-type", "application/json")
                        .body(Body::from(body))
                        .unwrap(),
                )
                .await
                .unwrap();
            let status = response.status();
            let body = axum::body::to_bytes(response.into_body(), usize::MAX)
                .await
                .unwrap();
            (
                status,
                serde_json::from_slice::<serde_json::Value>(&body).unwrap_or_default(),
            )
        }
    };

    // The import is held, yet InsertMedia answers and the drive reports the image.
    let (status, _) = tokio::time::timeout(
        Duration::from_secs(5),
        send("POST", insert.clone(), r#"{"Image": "http://iso/os.iso"}"#),
    )
    .await
    .expect("InsertMedia waited for the queued import");
    assert!(status.is_success(), "{status}");
    let (_, body) = send("GET", drive.clone(), "").await;
    assert_eq!(body["Inserted"], true);
    assert_eq!(body["Image"], "http://iso/os.iso");

    // A queued change that fails leaves the drive empty. The second insert waits for the first
    // change, which holds the drive, before it is queued.
    std::fs::remove_file(path.join("hold-media")).unwrap();
    let (status, _) = send(
        "POST",
        insert.clone(),
        r#"{"Image": "http://iso/fail.iso"}"#,
    )
    .await;
    assert!(status.is_success(), "{status}");
    let mut body = serde_json::Value::Null;
    for _ in 0..500 {
        body = send("GET", drive.clone(), "").await.1;
        if body["Inserted"] == false {
            break;
        }
        tokio::time::sleep(Duration::from_millis(10)).await;
    }
    assert_eq!(body["Inserted"], false, "{body}");
    stop.cancel();
    tasks.shutdown().await;
}

impl StubDomain {
    /// A stub domain with the backend's two virtual media drives, `Cd` and `ConfigCd`.
    async fn start_with_media(reinsert_virtual_media_on_start: bool) -> Self {
        let directory = tempfile::tempdir().unwrap();
        for (file, contents) in [("exit-code", "0"), ("release", ""), ("media-devices", "")] {
            std::fs::write(directory.path().join(file), contents).unwrap();
        }
        let stop = CancellationToken::new();
        let (actor, callbacks) = LibvirtActor::new(
            Config {
                state_file: None,
                virsh_path: PathBuf::from(env!("CARGO_MANIFEST_DIR"))
                    .join("src/libvirt/testdata/fake-virsh"),
                uri: format!("test://{}", directory.path().display()),
                domain: "test-domain".into(),
                virtual_media_targets: [
                    ("Cd".to_owned(), "sdb".to_owned()),
                    ("ConfigCd".to_owned(), "sdc".to_owned()),
                ]
                .into(),
                restart_loads_persistent_definition: true,
                virtual_media_timeout: None,
                virtual_media_returns_when_queued: false,
                reinsert_virtual_media_on_start,
            },
            stop.clone().drop_guard(),
        );
        let callbacks = Arc::new(callbacks);
        let drive = |id: &'static str| crate::VirtualMediaDeviceConfig {
            id: id.into(),
            name: id.into(),
            media_types: vec!["CD".into()],
        };
        let (router, state) = crate::machine_router(
            &host_info(HardwareType::GenericAmi),
            callbacks.clone(),
            "test".into(),
            false,
            MachineRouterOptions {
                virtual_media_devices: Some(vec![drive("Cd"), drive("ConfigCd")]),
                ..Default::default()
            },
        );
        let state = Arc::new(state);
        let mut tasks = JoinSet::new();
        actor.run(&state, &mut tasks, stop.clone()).await.unwrap();
        Self {
            directory,
            router,
            state,
            callbacks,
            stop,
            tasks,
        }
    }

    fn drive(&self, device_id: &str) -> String {
        let system = self.state.system_state.primary_system_odata_id().unwrap();
        format!("{system}/VirtualMedia/{device_id}")
    }

    async fn insert(&self, device_id: &str, image: &str) {
        let (status, body) = self
            .request(
                "POST",
                &format!("{}/Actions/VirtualMedia.InsertMedia", self.drive(device_id)),
                &format!(r#"{{"Image": "{image}"}}"#),
            )
            .await;
        assert!(status.is_success(), "{status}: {body}");
    }

    /// Sends a Redfish reset and returns the commands it ran, once `last` has run.
    async fn reset(&self, reset_type: &str, last: &str) -> Vec<String> {
        let before = self.log().len();
        let system = self.state.system_state.primary_system_odata_id().unwrap();
        let (status, _) = tokio::time::timeout(
            Duration::from_secs(5),
            self.request(
                "POST",
                &format!("{system}/Actions/ComputerSystem.Reset"),
                &format!(r#"{{"ResetType":"{reset_type}"}}"#),
            ),
        )
        .await
        .expect("the reset answered once it was queued");
        assert_eq!(status, StatusCode::OK);
        self.commands_after(before, last).await
    }

    /// The commands run after the first `before`, once a command starting with `last` has run.
    async fn commands_after(&self, before: usize, last: &str) -> Vec<String> {
        tokio::time::timeout(Duration::from_secs(5), async {
            loop {
                let commands = self.log()[before..].to_vec();
                if commands.iter().any(|line| line.starts_with(last)) {
                    return commands;
                }
                tokio::time::sleep(Duration::from_millis(10)).await;
            }
        })
        .await
        .unwrap_or_else(|_| panic!("{last} did not run: {:?}", self.log()))
    }
}

/// The media changes in `commands`, as the image each one inserts, or "" for an eject.
fn media_changes(commands: &[String]) -> Vec<String> {
    commands
        .iter()
        .filter_map(|line| line.strip_prefix("media "))
        .map(|xml| {
            ["os.iso", "config.iso", "fail.iso"]
                .into_iter()
                .find(|image| xml.contains(&format!("name=\"/{image}\"")))
                .unwrap_or_default()
                .to_owned()
        })
        .collect()
}

fn position(commands: &[String], command: &str) -> usize {
    commands
        .iter()
        .position(|line| line.starts_with(command))
        .unwrap_or_else(|| panic!("{command} did not run: {commands:?}"))
}

/// With `reinsert_virtual_media_on_start`, a restart fetches each inserted URL medium again, in
/// drive order, before it restarts the guest; without it, a restart changes no media.
#[tokio::test]
async fn a_restart_fetches_inserted_url_media_again_only_when_configured() {
    for reinsert in [false, true] {
        let domain = StubDomain::start_with_media(reinsert).await;
        domain.insert("ConfigCd", "http://iso/config.iso").await;
        domain.insert("Cd", "http://iso/os.iso").await;
        let commands = domain.reset("ForceRestart", "reset test-domain").await;
        if reinsert {
            assert_eq!(
                media_changes(&commands),
                ["os.iso", "config.iso"],
                "{commands:?}"
            );
            assert!(
                commands.iter().rposition(|line| line.starts_with("media"))
                    < Some(position(&commands, "reset")),
                "the media are fetched before the restart: {commands:?}"
            );
        } else {
            assert!(media_changes(&commands).is_empty(), "{commands:?}");
        }
        domain.stop().await;
    }
}

/// Every command that starts the guest fetches the media again, after a power cycle has stopped
/// it; a command that keeps the boot configuration its session prepared does not.
#[tokio::test]
async fn every_power_command_that_starts_the_guest_fetches_the_media_again() {
    let domain = StubDomain::start_with_media(true).await;
    domain.insert("Cd", "http://iso/os.iso").await;
    let mut session = domain.callbacks.session().await.unwrap();
    for (reset_type, order) in [
        (
            ResourceResetType::PowerCycle,
            &["destroy", "media", "start"][..],
        ),
        (ResourceResetType::On, &["media", "start"][..]),
        (ResourceResetType::GracefulRestart, &["media", "reboot"][..]),
        (ResourceResetType::ForceRestart, &["media", "reset"][..]),
    ] {
        let before = domain.log().len();
        session
            .power(reset_type, SessionBootOrder::Apply)
            .await
            .unwrap();
        let commands = domain.log()[before..].to_vec();
        assert_eq!(
            media_changes(&commands),
            ["os.iso"],
            "{reset_type:?}: {commands:?}"
        );
        let positions: Vec<_> = order
            .iter()
            .map(|command| position(&commands, command))
            .collect();
        assert!(positions.is_sorted(), "{reset_type:?}: {commands:?}");
    }
    let before = domain.log().len();
    session
        .power(ResourceResetType::ForceRestart, SessionBootOrder::Keep)
        .await
        .unwrap();
    assert!(media_changes(&domain.log()[before..]).is_empty());
    session
        .power(ResourceResetType::ForceOff, SessionBootOrder::Apply)
        .await
        .unwrap();
    assert!(media_changes(&domain.log()[before..]).is_empty());
    drop(session);
    domain.stop().await;
}

#[tokio::test]
async fn a_restart_without_inserted_media_changes_no_media() {
    let domain = StubDomain::start_with_media(true).await;
    let commands = domain.reset("ForceRestart", "reset test-domain").await;
    assert!(media_changes(&commands).is_empty(), "{commands:?}");
    domain.stop().await;
}

/// The Reset response does not wait for the media to be fetched again.
#[tokio::test]
async fn a_reset_answers_before_the_media_are_fetched_again() {
    let domain = StubDomain::start_with_media(true).await;
    domain.insert("Cd", "http://iso/os.iso").await;
    std::fs::write(domain.directory.path().join("hold-media"), "").unwrap();
    let before = domain.log().len();
    let system = domain.state.system_state.primary_system_odata_id().unwrap();
    let (status, _) = tokio::time::timeout(
        Duration::from_secs(5),
        domain.request(
            "POST",
            &format!("{system}/Actions/ComputerSystem.Reset"),
            r#"{"ResetType":"ForceRestart"}"#,
        ),
    )
    .await
    .expect("the reset waited for the media");
    assert_eq!(status, StatusCode::OK);
    domain.commands_after(before, "media").await;
    assert!(!domain.log().iter().any(|line| line == "reset test-domain"));
    std::fs::remove_file(domain.directory.path().join("hold-media")).unwrap();
    domain.commands_after(before, "reset test-domain").await;
    domain.stop().await;
}

/// A medium that cannot be fetched again is ejected and the drive reports empty, so the guest
/// cannot boot a stale copy unreported; the restart still runs.
#[tokio::test]
async fn a_medium_that_cannot_be_fetched_again_is_ejected_before_the_restart() {
    let domain = StubDomain::start_with_media(true).await;
    domain.insert("Cd", "http://iso/os.iso").await;
    std::fs::write(domain.directory.path().join("fail-media"), "").unwrap();
    let commands = domain.reset("ForceRestart", "reset test-domain").await;
    assert_eq!(media_changes(&commands), ["os.iso", ""], "{commands:?}");
    assert!(
        commands.iter().rposition(|line| line.starts_with("media"))
            < Some(position(&commands, "reset")),
        "{commands:?}"
    );
    let (_, body) = domain.request("GET", &domain.drive("Cd"), "").await;
    assert_eq!(body["Inserted"], false, "{body}");
    domain.stop().await;
}
