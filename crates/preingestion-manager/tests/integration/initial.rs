// SPDX-FileCopyrightText: Copyright (c) 2026 NVIDIA CORPORATION & AFFILIATES. All rights reserved.
// SPDX-License-Identifier: Apache-2.0

use std::net::IpAddr;
use std::sync::Arc;

use bmc_backend::BmcConnector;
use carbide_preingestion_manager::PreingestionManager;
use carbide_redfish::libredfish::test_support::{
    RedfishAuthKind, RedfishSim, RedfishSimAction, RedfishSimTimepoint,
};
use carbide_secrets::credentials::{
    BmcCredentialType, CredentialKey, CredentialWriter as _, Credentials,
};
use carbide_test_harness::prelude::*;
use carbide_test_harness::test_support::default_config;
use carbide_uuid::machine::MachineInterfaceId;
use db::TransactionVending as _;
use db::credential_rotation::CredentialRotationType;
use mac_address::MacAddress;
use model::allocation_type::AllocationType;
use model::site_explorer::{
    EndpointExplorationReport, InitialBmcResetPhase, PreingestionState, ServiceRoot,
};
use sqlx::PgConnection;

use crate::common;

type TestResult<T = ()> = Result<T, Box<dyn std::error::Error>>;

fn manager(pool: &PgPool, env: &TestHarness) -> PreingestionManager {
    PreingestionManager::new(
        pool.clone(),
        default_config::get().preingestion_manager(),
        Arc::new(RedfishSim::default()),
        env.test_meter.meter(),
        None,
        None,
        None,
        env.api().work_lock_manager_handle(),
        vec![],
        env.api().instrumentation().clone(),
    )
}

const INTERFACE_MAC: &str = "02:00:00:00:00:70";

async fn insert_interface(
    txn: &mut PgConnection,
    name: &str,
    mac: &str,
    addresses: &[IpAddr],
) -> TestResult {
    let mac: MacAddress = mac.parse()?;
    let interface_id: MachineInterfaceId = sqlx::query_scalar(
        "WITH segment AS (
            INSERT INTO network_segments (name, version)
            VALUES ($1, 'V1-T0') RETURNING id
         ) INSERT INTO machine_interfaces (segment_id, mac_address, primary_interface, hostname)
           SELECT id, $2, false, $1 FROM segment RETURNING id",
    )
    .bind(name)
    .bind(mac)
    .fetch_one(&mut *txn)
    .await?;
    for address in addresses {
        db::machine_interface_address::insert(txn, interface_id, *address, AllocationType::Dhcp)
            .await?;
    }
    Ok(())
}

async fn insert_initial_endpoint(txn: &mut PgConnection, address: IpAddr) -> TestResult {
    common::insert_endpoint_version(txn, &address.to_string(), "1", "1.13.2", false).await?;
    db::explored_endpoints::set_preingestion_for_addresses(
        &[address],
        PreingestionState::Initial,
        txn,
    )
    .await?;
    Ok(())
}

async fn state(pool: &PgPool, address: IpAddr) -> TestResult<PreingestionState> {
    Ok(db::explored_endpoints::find_by_ips(pool, vec![address])
        .await?
        .pop()
        .expect("explored endpoint")
        .preingestion_state)
}

#[sqlx_test]
async fn ipv6_waits_for_allocated_ipv4_to_finish_preingestion(pool: PgPool) -> TestResult {
    let env = TestHarness::builder(pool.clone()).build().await;
    let ipv4: IpAddr = "192.0.2.70".parse()?;
    let ipv6: IpAddr = "2001:db8::70".parse()?;
    let mut txn = pool.txn_begin().await?;
    insert_interface(
        txn.as_mut(),
        "dual-stack-initial",
        INTERFACE_MAC,
        &[ipv6, ipv4],
    )
    .await?;
    insert_initial_endpoint(txn.as_mut(), ipv6).await?;
    txn.commit().await?;

    // The allocated IPv4 address is primary even before its first report arrives.
    manager(&pool, &env).run_single_iteration().await?;
    assert_eq!(state(&pool, ipv6).await?, PreingestionState::Initial);
    assert!(
        db::explored_endpoints::find_by_ips(&pool, vec![ipv4])
            .await?
            .is_empty()
    );

    let mut txn = pool.txn_begin().await?;
    insert_initial_endpoint(txn.as_mut(), ipv4).await?;
    db::explored_endpoints::set_waiting_for_explorer_refresh(ipv4, txn.as_mut()).await?;
    txn.commit().await?;
    for (scenario, primary_state) in [
        ("primary not started", PreingestionState::Initial),
        (
            "primary in progress",
            PreingestionState::InitialBMCReset {
                phase: InitialBmcResetPhase::Start { attempts: 3 },
            },
        ),
        (
            "primary failed",
            PreingestionState::Failed {
                reason: "repair the primary endpoint".to_string(),
            },
        ),
    ] {
        let mut txn = pool.txn_begin().await?;
        db::explored_endpoints::set_preingestion_for_addresses(
            &[ipv4],
            primary_state.clone(),
            txn.as_mut(),
        )
        .await?;
        txn.commit().await?;
        manager(&pool, &env).run_single_iteration().await?;
        assert_eq!(state(&pool, ipv4).await?, primary_state, "{scenario}");
        assert_eq!(
            state(&pool, ipv6).await?,
            PreingestionState::Initial,
            "{scenario}"
        );
    }

    // Retrying the failed primary admits only IPv4 to the account policy phase.
    let mut txn = pool.txn_begin().await?;
    db::explored_endpoints::set_preingestion_for_addresses(
        &[ipv4],
        PreingestionState::Initial,
        txn.as_mut(),
    )
    .await?;
    sqlx::query(
        "UPDATE explored_endpoints SET waiting_for_explorer_refresh = false WHERE address = $1",
    )
    .bind(ipv4)
    .execute(txn.as_mut())
    .await?;
    txn.commit().await?;
    manager(&pool, &env).run_single_iteration().await?;
    assert_eq!(
        state(&pool, ipv4).await?,
        PreingestionState::ApplyBmcAccountPolicy { last_error: None }
    );
    assert_eq!(state(&pool, ipv6).await?, PreingestionState::Initial);

    let mut txn = pool.txn_begin().await?;
    db::explored_endpoints::set_preingestion_complete(ipv4, txn.as_mut()).await?;
    txn.commit().await?;
    manager(&pool, &env).run_single_iteration().await?;
    for address in [ipv4, ipv6] {
        assert_eq!(state(&pool, address).await?, PreingestionState::Complete);
    }
    Ok(())
}

#[sqlx_test]
async fn initial_selection_is_local_to_each_interface(pool: PgPool) -> TestResult {
    let env = TestHarness::builder(pool.clone()).build().await;
    let ipv6_only: IpAddr = "2001:db8::70".parse()?;
    let other_segment_ipv4: IpAddr = "192.0.2.70".parse()?;
    let no_interface: IpAddr = "192.0.2.71".parse()?;
    let mut txn = pool.txn_begin().await?;
    // The same MAC on another segment must not make this IPv6-only interface secondary.
    insert_interface(txn.as_mut(), "ipv6-only", INTERFACE_MAC, &[ipv6_only]).await?;
    insert_interface(
        txn.as_mut(),
        "other-segment",
        INTERFACE_MAC,
        &[other_segment_ipv4],
    )
    .await?;
    let cases = [
        ("IPv6-only interface", ipv6_only),
        ("IPv4 on another interface", other_segment_ipv4),
        ("endpoint without an interface", no_interface),
    ];
    for (_, address) in cases {
        insert_initial_endpoint(txn.as_mut(), address).await?;
    }
    txn.commit().await?;

    manager(&pool, &env).run_single_iteration().await?;

    for (scenario, address) in cases {
        assert_eq!(
            state(&pool, address).await?,
            PreingestionState::ApplyBmcAccountPolicy { last_error: None },
            "{scenario}"
        );
    }
    Ok(())
}

/// A BMC under credential rotation, its stored root credentials, and the
/// preingestion state its account policy leaves it in.
struct PolicyCase {
    scenario: &'static str,
    address: &'static str,
    mac: &'static str,
    /// The site-wide root password version the BMC is on; `None` for retained
    /// credentials.
    sitewide_version: Option<i32>,
    stored: bool,
    expected_state: PreingestionState,
    policy_applied: bool,
}

/// Enrolls `mac` in BMC credential rotation at `sitewide_version` and, when
/// `stored`, stores its root credentials.
async fn enroll_bmc(
    txn: &mut PgConnection,
    env: &TestHarness,
    mac: &str,
    sitewide_version: Option<i32>,
    stored: bool,
) -> TestResult {
    let mac: MacAddress = mac.parse()?;
    db::credential_rotation::record_device_enrolled(
        txn,
        mac,
        CredentialRotationType::Bmc,
        sitewide_version,
    )
    .await?;
    if stored {
        env.api()
            .credential_manager()
            .set_credentials(
                &CredentialKey::BmcCredentials {
                    credential_type: BmcCredentialType::BmcRoot {
                        bmc_mac_address: mac,
                    },
                },
                &Credentials::new("1", "site-pass"),
            )
            .await
            .map_err(|error| error.to_string())?;
    }
    Ok(())
}

/// A preingestion manager whose stored-credential operations use `routed`
/// and whose account operations use `direct`, as nico-api's are.
fn policy_manager(
    pool: &PgPool,
    env: &TestHarness,
    routed: &Arc<RedfishSim>,
    direct: &Arc<RedfishSim>,
) -> PreingestionManager {
    PreingestionManager::new(
        pool.clone(),
        default_config::get().preingestion_manager(),
        routed.clone(),
        env.test_meter.meter(),
        None,
        None,
        Some(env.api().credential_manager().clone()),
        env.api().work_lock_manager_handle(),
        vec![],
        env.api().instrumentation().clone(),
    )
    .with_bmc_connector(BmcConnector::new_with_direct(
        routed.clone(),
        direct.clone().into(),
        None,
    ))
}

fn policy_applied(sim: &RedfishSim, since: &RedfishSimTimepoint, address: &str) -> bool {
    sim.actions_since(since)
        .for_host(address)
        .contains(&RedfishSimAction::SetMachinePasswordPolicy)
}

/// `Initial` admits a BMC to `ApplyBmcAccountPolicy` without touching it. That
/// state applies the default account policy as the BMC's stored site-wide
/// root credentials, on the direct pool because nico-bmc-proxy rejects
/// explicit credentials, and records the latest error while it cannot.
/// Retained credentials, which record no site-wide version, keep the BMC's
/// own policy.
#[sqlx_test]
async fn initial_applies_the_account_policy_to_site_wide_root_credentials(
    pool: PgPool,
) -> TestResult {
    let env = TestHarness::builder(pool.clone()).build().await;
    let reset = PreingestionState::InitialBMCReset {
        phase: InitialBmcResetPhase::Start { attempts: 0 },
    };
    let cases = [
        PolicyCase {
            scenario: "site-wide credentials",
            address: "192.0.2.71",
            mac: "02:00:00:00:00:71",
            sitewide_version: Some(0),
            stored: true,
            expected_state: reset.clone(),
            policy_applied: true,
        },
        PolicyCase {
            scenario: "retained credentials",
            address: "192.0.2.72",
            mac: "02:00:00:00:00:72",
            sitewide_version: None,
            stored: true,
            expected_state: reset,
            policy_applied: false,
        },
        PolicyCase {
            scenario: "site-wide credentials not yet stored",
            address: "192.0.2.73",
            mac: "02:00:00:00:00:73",
            sitewide_version: Some(0),
            stored: false,
            expected_state: PreingestionState::ApplyBmcAccountPolicy {
                last_error: Some("internal error: no stored BMC root credentials".to_string()),
            },
            policy_applied: false,
        },
    ];
    let mut txn = pool.txn_begin().await?;
    for case in &cases {
        let address: IpAddr = case.address.parse()?;
        insert_interface(txn.as_mut(), case.scenario, case.mac, &[address]).await?;
        insert_initial_endpoint(txn.as_mut(), address).await?;
        enroll_bmc(
            txn.as_mut(),
            &env,
            case.mac,
            case.sitewide_version,
            case.stored,
        )
        .await?;
    }
    txn.commit().await?;

    let routed = Arc::new(RedfishSim::default());
    let direct = Arc::new(RedfishSim::default());
    let start = direct.timepoint();
    let manager = policy_manager(&pool, &env, &routed, &direct);
    manager.run_single_iteration().await?;
    for case in &cases {
        assert_eq!(
            state(&pool, case.address.parse()?).await?,
            PreingestionState::ApplyBmcAccountPolicy { last_error: None },
            "{}",
            case.scenario
        );
        assert!(
            !policy_applied(&direct, &start, case.address),
            "{}: Initial must not touch the BMC",
            case.scenario
        );
    }

    manager.run_single_iteration().await?;
    for case in cases {
        assert_eq!(
            state(&pool, case.address.parse()?).await?,
            case.expected_state,
            "{}",
            case.scenario
        );
        assert_eq!(
            policy_applied(&direct, &start, case.address),
            case.policy_applied,
            "{}",
            case.scenario
        );
        assert!(
            !routed
                .create_client_calls()
                .iter()
                .any(|call| call.host == case.address && call.auth == RedfishAuthKind::Direct),
            "{}: explicit credentials must not take the routed pool",
            case.scenario
        );
    }
    Ok(())
}

/// A Lenovo BMC continues past its account policy only once the policy,
/// including IPMI access for the root account, has applied: a transient IPMI
/// failure keeps it in `ApplyBmcAccountPolicy` with the error, and the next
/// run retries.
#[sqlx_test]
async fn account_policy_retries_until_lenovo_ipmi_access_applies(pool: PgPool) -> TestResult {
    let env = TestHarness::builder(pool.clone()).build().await;
    let address: IpAddr = "192.0.2.74".parse()?;
    let mut txn = pool.txn_begin().await?;
    insert_interface(txn.as_mut(), "lenovo", "02:00:00:00:00:74", &[address]).await?;
    common::insert_endpoint_report(
        txn.as_mut(),
        &address.to_string(),
        &EndpointExplorationReport {
            service_root: Some(ServiceRoot {
                vendor: Some("Lenovo".to_string()),
                ..Default::default()
            }),
            ..Default::default()
        },
    )
    .await?;
    db::explored_endpoints::set_preingestion_for_addresses(
        &[address],
        PreingestionState::ApplyBmcAccountPolicy { last_error: None },
        txn.as_mut(),
    )
    .await?;
    enroll_bmc(txn.as_mut(), &env, "02:00:00:00:00:74", Some(0), true).await?;
    txn.commit().await?;

    let routed = Arc::new(RedfishSim::default());
    let direct = Arc::new(RedfishSim::default());
    let start = direct.timepoint();
    direct.seed_user("1", "site-pass");
    direct.fail_next_ipmi_access("transient IPMI repair failure");
    policy_manager(&pool, &env, &routed, &direct)
        .run_single_iteration()
        .await?;
    assert!(matches!(
        state(&pool, address).await?,
        PreingestionState::ApplyBmcAccountPolicy { last_error: Some(last_error) }
            if last_error.contains("transient IPMI repair failure")
    ));
    assert!(!direct.ipmi_account_access_enabled("1"));

    policy_manager(&pool, &env, &routed, &direct)
        .run_single_iteration()
        .await?;
    assert_eq!(
        state(&pool, address).await?,
        PreingestionState::InitialBMCReset {
            phase: InitialBmcResetPhase::Start { attempts: 0 },
        }
    );
    assert!(direct.ipmi_account_access_enabled("1"));
    assert!(policy_applied(&direct, &start, &address.to_string()));
    Ok(())
}
