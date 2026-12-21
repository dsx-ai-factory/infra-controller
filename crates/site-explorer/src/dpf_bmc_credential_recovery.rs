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

use std::collections::{HashMap, HashSet};
use std::net::SocketAddr;
use std::sync::Arc;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::time::Instant;

use carbide_secrets::credentials::{BmcCredentialType, CredentialKey, DpfBmcRotationCandidate};
use db::TransactionVending as _;
use db::work_lock_manager::WorkLockManagerHandle;
use futures_util::future::BoxFuture;
use itertools::Itertools;
use mac_address::MacAddress;
use model::site_explorer::EndpointExplorationError;
use sqlx::PgPool;
use tokio::sync::Semaphore;

use super::credentials::{BMC_AUTH_RETRY_DURATION, get_bmc_root_credential_key};
use super::{
    AuthenticatedBmcClient, Endpoint, EndpointExplorationService, EndpointExplorationTaskResult,
};

/// The production DPF SDK checks that the previously managed resources are gone.
pub type DpfBmcRecoveryDrainCheck =
    dyn Fn(String, String) -> BoxFuture<'static, Result<bool, String>> + Send + Sync;

/// Normal exploration never performs recovery, even if a row appeared after planning.
pub(super) async fn check_exploration_allowed(
    pool: &PgPool,
    mac: MacAddress,
) -> Result<(), EndpointExplorationError> {
    if let Some(pending) = pending_recovery(pool, mac).await? {
        let detail = if pending.detached {
            "waiting for periodic credential recovery"
        } else {
            "waiting for DPF credential rotation or teardown to finish"
        };
        return Err(recovery_error(mac, detail));
    }
    Ok(())
}

fn recovery_error(mac: MacAddress, detail: &str) -> EndpointExplorationError {
    EndpointExplorationError::Other {
        details: format!("DPF BMC credential recovery for {mac}: {detail}"),
    }
}

async fn pending_recovery(
    pool: &PgPool,
    mac: MacAddress,
) -> Result<Option<db::dpf_bmc_rotation::Recovery>, EndpointExplorationError> {
    db::dpf_bmc_rotation::get(pool, mac)
        .await
        .map_err(|_| recovery_error(mac, "could not read recovery record"))
}

/// Recovery records can outlive the DPF configuration that created them.
/// Without a drain check, a pending record still blocks BMC access.
#[derive(Default)]
pub(super) struct DpfBmcCredentialRecovery {
    drain: Option<(Arc<AuthenticatedBmcClient>, Box<DpfBmcRecoveryDrainCheck>)>,
    iteration: AtomicUsize,
}

pub(super) struct RecoveryTarget<'a> {
    endpoint: Endpoint<'a>,
    blocked: Option<EndpointExplorationError>,
}

impl DpfBmcCredentialRecovery {
    pub(super) fn new(
        bmc_client: Arc<AuthenticatedBmcClient>,
        check: Box<DpfBmcRecoveryDrainCheck>,
    ) -> Self {
        Self {
            drain: Some((bmc_client, check)),
            iteration: AtomicUsize::new(0),
        }
    }

    /// Rotate through the selected addresses of each pending BMC, independently of
    /// which address gave the BMC its position in the exploration plan.
    pub(super) fn select_targets<'a>(
        &self,
        endpoints: &[Endpoint<'a>],
        pending: &HashSet<MacAddress>,
    ) -> HashMap<MacAddress, RecoveryTarget<'a>> {
        if pending.is_empty() {
            return HashMap::new();
        }
        let iteration = self.iteration.fetch_add(1, Ordering::Relaxed);
        let groups = endpoints
            .iter()
            .copied()
            .filter(|endpoint| pending.contains(&endpoint.iface.mac_address))
            .into_group_map_by(|endpoint| endpoint.iface.mac_address);
        let mut targets = HashMap::with_capacity(groups.len());
        for (mac, mut addresses) in groups {
            addresses.sort_unstable_by_key(|endpoint| endpoint.target);
            let endpoint = addresses[iteration % addresses.len()];
            let locked_out = |endpoint: &Endpoint<'_>| {
                endpoint
                    .last_explored
                    .and_then(|e| e.report.last_exploration_error.as_ref())
                    .is_some_and(EndpointExplorationError::is_unauthorized)
            };
            // Never bypass an authentication latch through a different selected alias.
            let blocked = if locked_out(&endpoint) {
                Some(EndpointExplorationError::AvoidLockout)
            } else {
                addresses.iter().find(|e| locked_out(e)).map(|alias| EndpointExplorationError::Other {
                    details: format!(
                        "DPF BMC credential recovery for {mac} at {} is blocked by the authentication failure at selected alias {}; resolve that failure before retrying",
                        endpoint.target, alias.target,
                    ),
                })
            };
            targets.insert(mac, RecoveryTarget { endpoint, blocked });
        }
        targets
    }

    pub(super) async fn recover_endpoint<'a>(
        &self,
        target: RecoveryTarget<'a>,
        pool: &PgPool,
        manager: &WorkLockManagerHandle,
        service: &EndpointExplorationService,
        concurrency_limiter: &Semaphore,
    ) -> Option<EndpointExplorationTaskResult<'a>> {
        let start = Instant::now();
        let _permit = concurrency_limiter
            .acquire()
            .await
            .expect("Semaphore can't be closed");
        let endpoint = target.endpoint;
        let Some(_guard) = service.try_claim_endpoint(endpoint.target.ip()) else {
            tracing::info!(
                bmc_ip_address = %endpoint.target.ip(),
                "Skipping DPF BMC credential recovery; endpoint already in progress"
            );
            return None;
        };
        let recovery_start = Instant::now();
        // Cleanup needs no BMC login, even when the selected alias is locked out.
        // Success defers inventory to a later iteration without writing a report.
        let error = self
            .recover_if_pending(
                pool,
                manager,
                endpoint.target,
                endpoint.iface.mac_address,
                target.blocked.as_ref(),
            )
            .await
            .err()?;
        let error = match target.blocked {
            // A failed lease, drain check or cleanup must not clear a sticky latch.
            Some(blocked @ EndpointExplorationError::AvoidLockout) => blocked,
            Some(blocked)
                if blocked == error
                    && !endpoint
                        .last_explored
                        .is_some_and(|e| e.exploration_requested) =>
            {
                return None;
            }
            _ => error,
        };
        Some(
            service
                .finish_periodic_attempt(endpoint, Err(error), start, recovery_start.elapsed())
                .await,
        )
    }

    /// Restore the credential of a force-deleted DPU before normal exploration.
    /// The deletion transaction detaches the row by BMC MAC. Wait for old DPF
    /// resources to drain because they could still change the hardware password.
    async fn recover_if_pending(
        &self,
        pool: &PgPool,
        manager: &WorkLockManagerHandle,
        address: SocketAddr,
        mac: MacAddress,
        auth_block: Option<&EndpointExplorationError>,
    ) -> Result<(), EndpointExplorationError> {
        use DpfBmcRotationCandidate::{Previous, Target};
        use db::dpf_bmc_rotation as recovery;
        use model::bmc_suppression::{BmcSuppressionSource, BmcSuppressionSubsystem};

        let error = |detail: &str| recovery_error(mac, detail);
        let Some(pending) = pending_recovery(pool, mac).await? else {
            return Ok(());
        };
        if (!pending.detached || pending.patch_pending)
            && let Some(blocked) = auth_block
        {
            return Err(blocked.clone());
        }
        if !pending.detached {
            return Err(error(
                "waiting for DPF credential rotation or teardown to finish",
            ));
        }
        let Some((bmc_client, check)) = &self.drain else {
            return Err(error(
                "waiting for DPF to confirm that the old resources have drained",
            ));
        };
        let lease = manager
            .try_acquire_lock(recovery::work_key(&pending.host_machine_id))
            .await
            .map_err(|_| error("waiting to acquire the recovery work lock"))?;
        let Some(current) = pending_recovery(pool, mac).await? else {
            return Ok(());
        };
        if current.operation_id != pending.operation_id || !current.detached {
            return Err(error(
                "waiting for DPF credential rotation or teardown to finish",
            ));
        }
        let device_id = mac.to_string().to_lowercase().replace(':', "-");
        if !check(current.host_dpf_id.clone(), device_id)
            .await
            .map_err(|detail| error(&detail))?
        {
            return Err(error("waiting for the old DPF resources to drain"));
        }

        let store = bmc_client.credential_client.manager();
        let key = |candidate| CredentialKey::BmcCredentials {
            credential_type: BmcCredentialType::DpfBmcRotation {
                operation_id: *current.operation_id.as_bytes(),
                candidate,
            },
        };
        if current.patch_pending {
            // The phase may have changed before we acquired the work lock.
            if let Some(blocked) = auth_block {
                return Err(blocked.clone());
            }
            let read = |candidate| async move {
                store
                    .get_credentials_from_writer(&key(candidate))
                    .await
                    .map_err(|_| error("could not read the saved credential"))?
                    .ok_or_else(|| error("saved credential is missing"))
            };
            let redfish = &bmc_client.redfish_client;
            let target = read(Target).await?;
            let (credential, version) = match redfish
                .validate_bmc_root_credentials(address, mac, target.clone())
                .await
            {
                Ok(()) => (target, Some(current.target_version)),
                Err(EndpointExplorationError::Unauthorized { .. }) => {
                    let previous = read(Previous).await?;
                    if previous == target {
                        return Err(recovery_rejected(mac));
                    }
                    tokio::time::sleep(BMC_AUTH_RETRY_DURATION).await;
                    match redfish
                        .validate_bmc_root_credentials(address, mac, previous.clone())
                        .await
                    {
                        Ok(()) => (previous, current.previous_version),
                        Err(EndpointExplorationError::Unauthorized { .. }) => {
                            return Err(recovery_rejected(mac));
                        }
                        Err(_) => return Err(error("could not verify the previous credential")),
                    }
                }
                Err(_) => return Err(error("could not verify the pending credential")),
            };
            store
                .set_credentials(&get_bmc_root_credential_key(mac), &credential)
                .await
                .map_err(|_| error("could not save the verified credential"))?;
            let mut txn = pool
                .txn_begin()
                .await
                .map_err(|_| error("could not start recovery transaction"))?;
            lease
                .fence_transaction(&mut txn)
                .await
                .map_err(|_| error("lost the recovery work lock"))?;
            db::bmc_redfish_session::delete_by_mac(&mut txn, mac)
                .await
                .map_err(|_| error("could not invalidate old BMC sessions"))?;
            recovery::record_applied_version(&mut txn, mac, version)
                .await
                .map_err(|_| error("could not record the verified version"))?;
            recovery::set_patch_pending(&mut txn, mac, current.operation_id, false)
                .await
                .map_err(|_| error("could not resolve the recovery record"))?;
            txn.commit()
                .await
                .map_err(|_| error("could not commit the verified credential"))?;
            return Err(error(
                "verified the credential; waiting to finish recovery cleanup",
            ));
        }
        // Delete the saved copies only after the verified credential is durable.
        for candidate in [Previous, Target] {
            store
                .delete_credentials(&key(candidate))
                .await
                .map_err(|_| error("could not remove the saved recovery credential"))?;
        }
        let mut txn = pool
            .txn_begin()
            .await
            .map_err(|_| error("could not start recovery cleanup transaction"))?;
        lease
            .fence_transaction(&mut txn)
            .await
            .map_err(|_| error("lost the recovery work lock"))?;
        recovery::remove(&mut txn, mac, current.operation_id)
            .await
            .map_err(|_| error("could not remove the recovery record"))?;
        db::bmc_suppression::delete_many_for_source(
            &mut txn,
            &[mac],
            BmcSuppressionSubsystem::SiteExplorer,
            BmcSuppressionSource::BmcCredentialRotation,
        )
        .await
        .map_err(|_| error("could not release the rotation suppression"))?;
        txn.commit()
            .await
            .map_err(|_| error("could not commit recovery cleanup"))?;
        Ok(())
    }
}

fn recovery_rejected(mac: MacAddress) -> EndpointExplorationError {
    EndpointExplorationError::Unauthorized {
        details: format!(
            "no saved DPF BMC credential authenticated for {mac}; operator recovery is required"
        ),
        response_body: None,
        response_code: None,
    }
}

#[cfg(test)]
mod tests {
    use std::sync::atomic::{AtomicBool, Ordering};

    use carbide_redfish::libredfish::test_support::RedfishSim;
    use carbide_secrets::credentials::Credentials;
    use carbide_secrets::test_support::credentials::TestCredentialManager;
    use carbide_test_harness::prelude::{sqlx_test, sqlx_testing};
    use carbide_utils::test_support::test_meter::TestMeter;

    use super::*;

    #[sqlx_test]
    async fn dpf_force_delete_recovers_the_exact_credential_after_drain(pool: PgPool) {
        use DpfBmcRotationCandidate::{Previous, Target};
        use db::credential_rotation::{CredentialRotationType, device_rotation_operation_state};
        use db::dpf_bmc_rotation as recovery;

        let host_id = model::test_support::machine_snapshot::host_machine_id();
        let test_meter = TestMeter::default();
        let address = "127.0.0.1:443".parse().unwrap();
        let sim = Arc::new(RedfishSim::default());
        sim.set_enforce_auth(true);
        let client = Arc::new(AuthenticatedBmcClient::new(
            sim.clone().into(),
            carbide_redfish::nv_redfish::new_pool(Default::default()),
            None,
            carbide_ipmi::test_support(),
            Arc::new(TestCredentialManager::default()),
        ));
        let drained = Arc::new(AtomicBool::new(false));
        let observed_drain = drained.clone();
        let mut tasks = tokio::task::JoinSet::new();
        let locks = db::work_lock_manager::start(
            &mut tasks,
            pool.clone(),
            Default::default(),
            carbide_instrument::Instrumentation::new(test_meter.meter()),
        )
        .await
        .unwrap();
        let recovery = DpfBmcCredentialRecovery::new(
            client.clone(),
            Box::new(move |_, _| {
                let observed_drain = observed_drain.clone();
                Box::pin(async move { Ok(observed_drain.load(Ordering::Relaxed)) })
            }),
        );
        let store = client.credential_client.manager();

        for (mac, hardware_password, expected_version) in [
            ("02:00:00:00:00:01", "pending-password", Some(3)),
            ("02:00:00:00:00:02", "previous-password", Some(2)),
            ("02:00:00:00:00:03", "unrecognized-password", None),
        ] {
            let mac = mac.parse().unwrap();
            let id = uuid::Uuid::new_v4();
            sim.seed_user("root", hardware_password);
            let mut txn = pool.txn_begin().await.unwrap();
            recovery::insert(
                &mut txn,
                &recovery::Recovery {
                    device_mac: mac,
                    operation_id: id,
                    host_machine_id: host_id.to_string(),
                    host_dpf_id: "02-00-00-00-00-10".to_string(),
                    previous_version: Some(2),
                    target_version: 3,
                    patch_pending: false,
                    detached: false,
                },
            )
            .await
            .unwrap();
            recovery::set_patch_pending(&mut txn, mac, id, true)
                .await
                .unwrap();
            recovery::detach(&mut txn, &host_id, &[mac]).await.unwrap();
            txn.commit().await.unwrap();
            for (candidate, password) in [
                (Previous, "previous-password"),
                (Target, "pending-password"),
            ] {
                store
                    .set_credentials(
                        &CredentialKey::BmcCredentials {
                            credential_type: BmcCredentialType::DpfBmcRotation {
                                operation_id: *id.as_bytes(),
                                candidate,
                            },
                        },
                        &Credentials::new("root", password),
                    )
                    .await
                    .unwrap();
            }
            drained.store(false, Ordering::Relaxed);
            let attempts = sim.auth_attempts().len();
            assert!(
                recovery
                    .recover_if_pending(&pool, &locks, address, mac, None)
                    .await
                    .is_err()
            );
            assert_eq!(
                sim.auth_attempts().len(),
                attempts,
                "orphaned DPF resources must block re-ingestion"
            );

            drained.store(true, Ordering::Relaxed);
            let error = recovery
                .recover_if_pending(&pool, &locks, address, mac, None)
                .await
                .unwrap_err();
            let pending = recovery::get(&pool, mac).await.unwrap().unwrap();
            assert_eq!(pending.patch_pending, expected_version.is_none());
            if let Some(version) = expected_version {
                recovery
                    .recover_if_pending(&pool, &locks, address, mac, None)
                    .await
                    .unwrap();
                assert!(recovery::get(&pool, mac).await.unwrap().is_none());
                assert_eq!(
                    store
                        .get_credentials(&get_bmc_root_credential_key(mac))
                        .await
                        .unwrap(),
                    Some(Credentials::new("root", hardware_password)),
                );
                assert_eq!(
                    device_rotation_operation_state(&pool, CredentialRotationType::Bmc, mac)
                        .await
                        .unwrap()
                        .unwrap()
                        .current_version,
                    Some(version),
                );
            } else {
                assert!(matches!(
                    client.credential_client.get_bmc_root_credentials(mac).await,
                    Err(EndpointExplorationError::MissingCredentials { .. }),
                ));
                assert!(error.is_unauthorized());
                assert!(
                    device_rotation_operation_state(&pool, CredentialRotationType::Bmc, mac)
                        .await
                        .unwrap()
                        .is_none()
                );
            }
        }
    }
}
