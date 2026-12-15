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

use std::collections::{HashSet, VecDeque};
use std::net::{IpAddr, SocketAddr};
use std::sync::{Arc, Mutex};
use std::time::Instant;

use carbide_secrets::credentials::Credentials;
use futures_util::StreamExt;
use futures_util::stream::FuturesUnordered;
use model::expected_entity::ExpectedEntity;
use model::machine::MachineInterfaceSnapshot;
use model::site_explorer::{EndpointExplorationError, ExploredEndpoint};
use tokio::sync::{Notify, OwnedSemaphorePermit, Semaphore, oneshot};
use tokio::task::JoinHandle;
use tracing::Instrument;
use tracing::instrument::WithSubscriber;

use super::endpoint_exploration_service::EndpointExplorationTaskResult;
#[cfg(feature = "test-support")]
use super::errors::{SiteExplorerError, SiteExplorerResult};
use super::{Endpoint, EndpointExplorationService};

/// The inventory snapshot retained while a probe outlives its planning iteration.
pub(super) struct OwnedEndpoint {
    pub(super) target: SocketAddr,
    pub(super) iface: MachineInterfaceSnapshot,
    pub(super) last_explored: Option<ExploredEndpoint>,
    pub(super) expected: Option<ExpectedEntity>,
    pub(super) pause_ingestion_and_poweron: bool,
}

impl From<Endpoint<'_>> for OwnedEndpoint {
    fn from(endpoint: Endpoint<'_>) -> Self {
        Self {
            target: endpoint.target,
            iface: endpoint.iface.clone(),
            last_explored: endpoint.last_explored.cloned(),
            expected: endpoint.expected.map(|expected| match expected {
                ExpectedEntity::Machine(value) => ExpectedEntity::Machine(value.clone()),
                ExpectedEntity::PowerShelf(value) => ExpectedEntity::PowerShelf(value.clone()),
                ExpectedEntity::Switch(value) => ExpectedEntity::Switch(value.clone()),
            }),
            pause_ingestion_and_poweron: endpoint.pause_ingestion_and_poweron,
        }
    }
}

impl OwnedEndpoint {
    pub(super) fn as_endpoint(&self) -> Endpoint<'_> {
        Endpoint {
            target: self.target,
            iface: &self.iface,
            last_explored: self.last_explored.as_ref(),
            expected: self.expected.as_ref(),
            pause_ingestion_and_poweron: self.pause_ingestion_and_poweron,
        }
    }
}

pub(super) enum PlannedWork {
    Inventory {
        endpoint: Box<OwnedEndpoint>,
        credentials: Arc<Result<Credentials, EndpointExplorationError>>,
    },
    /// The credential operation stays scoped to the iteration; only its ordered
    /// admission and occupied slot are owned by the background worker.
    CredentialAdmission {
        admitted: oneshot::Sender<OwnedSemaphorePermit>,
        finished: oneshot::Receiver<()>,
    },
}

pub(super) struct ProbeBatch {
    work: VecDeque<PlannedWork>,
    queued_at: Instant,
    span: tracing::Span,
}

impl ProbeBatch {
    pub(super) fn new(work: Vec<PlannedWork>) -> Self {
        Self {
            work: work.into(),
            queued_at: Instant::now(),
            span: tracing::Span::current(),
        }
    }
}

#[derive(Default)]
struct ProbeState {
    pending: Option<ProbeBatch>,
    in_flight: HashSet<IpAddr>,
    completed: Vec<EndpointExplorationTaskResult>,
}

#[derive(Default)]
struct Shared {
    state: Mutex<ProbeState>,
    configured: Notify,
    #[cfg(feature = "test-support")]
    progress: Notify,
}

pub(super) struct PeriodicEndpointExplorer {
    shared: Arc<Shared>,
    task: Option<JoinHandle<()>>,
}

impl PeriodicEndpointExplorer {
    pub(super) fn start(service: Arc<EndpointExplorationService>, concurrency: usize) -> Self {
        let shared = Arc::new(Shared::default());
        let concurrency_limiter = Arc::new(Semaphore::new(concurrency));
        let task = tokio::spawn(
            Self::run(shared.clone(), service, concurrency_limiter, concurrency)
                .with_current_subscriber(),
        );
        Self {
            shared,
            task: Some(task),
        }
    }

    pub(super) fn is_finished(&self) -> bool {
        self.task.as_ref().is_none_or(JoinHandle::is_finished)
    }

    pub(super) async fn stop(&mut self) {
        if let Some(task) = self.task.take() {
            task.abort();
            if let Err(error) = task.await
                && !error.is_cancelled()
            {
                tracing::error!(%error, "Periodic endpoint explorer task failed");
            }
        }
    }

    pub(super) async fn stopped(&mut self) -> super::errors::SiteExplorerError {
        let result = self.task.as_mut().expect("explorer is running").await;
        self.task = None;
        super::errors::SiteExplorerError::internal(format!(
            "periodic endpoint explorer stopped: {result:?}"
        ))
    }

    pub(super) fn take_completed(&self) -> (Vec<EndpointExplorationTaskResult>, HashSet<IpAddr>) {
        let mut state = self.shared.state.lock().unwrap();
        (
            std::mem::take(&mut state.completed),
            state.in_flight.clone(),
        )
    }

    /// Replace queued work. Foreground credential operations finish before a
    /// planning iteration returns, so a later pass replaces only queued probes.
    pub(super) fn configure(&self, batch: Option<ProbeBatch>) {
        self.shared.state.lock().unwrap().pending = batch.filter(|batch| !batch.work.is_empty());
        self.shared.configured.notify_one();
    }

    #[cfg(feature = "test-support")]
    pub(super) async fn finish_batch(
        &mut self,
    ) -> SiteExplorerResult<Vec<EndpointExplorationTaskResult>> {
        loop {
            {
                let mut state = self.shared.state.lock().unwrap();
                if state.pending.is_none() && state.in_flight.is_empty() {
                    return Ok(std::mem::take(&mut state.completed));
                }
            }
            tokio::select! {
                _ = self.shared.progress.notified() => {}
                result = self.task.as_mut().expect("explorer is running") => {
                    self.task = None;
                    return Err(SiteExplorerError::internal(format!("periodic endpoint explorer stopped: {result:?}")));
                }
            }
        }
    }

    async fn run(
        shared: Arc<Shared>,
        service: Arc<EndpointExplorationService>,
        concurrency_limiter: Arc<Semaphore>,
        concurrency: usize,
    ) {
        let mut probes = FuturesUnordered::new();
        loop {
            {
                let mut state = shared.state.lock().unwrap();
                while probes.len() < concurrency {
                    let Some(batch) = state.pending.as_mut() else {
                        break;
                    };
                    let Some(work) = batch.work.pop_front() else {
                        state.pending = None;
                        #[cfg(feature = "test-support")]
                        shared.progress.notify_one();
                        break;
                    };
                    let queued_at = batch.queued_at;
                    let span = batch.span.clone();
                    let guard = if let PlannedWork::Inventory { endpoint, .. } = &work {
                        let Some(guard) = service.try_claim_endpoint(endpoint.target.ip()) else {
                            tracing::info!(bmc_ip_address = %endpoint.target.ip(), "Skipping periodic endpoint exploration; endpoint already in progress");
                            continue;
                        };
                        state.in_flight.insert(endpoint.target.ip());
                        Some(guard)
                    } else {
                        None
                    };
                    let service = &service;
                    let limiter = &concurrency_limiter;
                    probes.push(
                        async move {
                            match work {
                                PlannedWork::Inventory {
                                    endpoint,
                                    credentials,
                                } => {
                                    let address = endpoint.target.ip();
                                    let result = service
                                        .probe_endpoint(
                                            endpoint.as_endpoint(),
                                            guard.expect("inventory endpoint is claimed"),
                                            limiter,
                                            queued_at,
                                            &credentials,
                                        )
                                        .await;
                                    (Some(address), result)
                                }
                                PlannedWork::CredentialAdmission { admitted, finished } => {
                                    let permit = limiter
                                        .clone()
                                        .acquire_owned()
                                        .await
                                        .expect("Semaphore can't be closed");
                                    if admitted.send(permit).is_ok() {
                                        // Both completion and sender cancellation release the slot.
                                        finished.await.ok();
                                    }
                                    (None, None)
                                }
                            }
                        }
                        .instrument(span),
                    );
                }
            }
            tokio::select! {
                _ = shared.configured.notified() => {}
                Some((address, result)) = probes.next() => {
                    let mut state = shared.state.lock().unwrap();
                    if let Some(address) = address { state.in_flight.remove(&address); }
                    if let Some(result) = result { state.completed.push(result); }
                    #[cfg(feature = "test-support")]
                    shared.progress.notify_one();
                }
            }
        }
    }
}

impl Drop for PeriodicEndpointExplorer {
    fn drop(&mut self) {
        if let Some(task) = &self.task {
            task.abort();
        }
    }
}

#[cfg(test)]
mod tests {
    use std::time::Duration;

    use carbide_test_harness::prelude::{sqlx_test, sqlx_testing};
    use model::site_explorer::EndpointExplorationReport;
    use sqlx::PgPool;

    use super::*;
    use crate::test_support::{MockBmcRootReader, MockEndpointExplorer};

    fn service(pool: PgPool, explorer: MockEndpointExplorer) -> Arc<EndpointExplorationService> {
        Arc::new(EndpointExplorationService::new(
            pool,
            Arc::new(explorer),
            MockBmcRootReader::initialized(),
            Arc::default(),
        ))
    }

    fn inventory(explorer: &MockEndpointExplorer) -> PlannedWork {
        let address = "192.0.2.1".parse().unwrap();
        explorer.insert_endpoints(vec![(address, EndpointExplorationReport::default())]);
        PlannedWork::Inventory {
            endpoint: Box::new(OwnedEndpoint {
                target: SocketAddr::new(address, 443),
                iface: MachineInterfaceSnapshot::mock_with_mac(
                    "02:00:00:00:00:01".parse().unwrap(),
                ),
                last_explored: None,
                expected: None,
                pause_ingestion_and_poweron: false,
            }),
            credentials: Arc::new(Ok(Credentials::new("root", "stored-password"))),
        }
    }

    fn credential_admission() -> (
        PlannedWork,
        oneshot::Receiver<OwnedSemaphorePermit>,
        oneshot::Sender<()>,
    ) {
        let (admitted, admission) = oneshot::channel();
        let (finished, completion) = oneshot::channel();
        (
            PlannedWork::CredentialAdmission {
                admitted,
                finished: completion,
            },
            admission,
            finished,
        )
    }

    async fn admitted(admission: oneshot::Receiver<OwnedSemaphorePermit>) -> OwnedSemaphorePermit {
        tokio::time::timeout(Duration::from_secs(10), admission)
            .await
            .expect("timed out waiting for credential admission")
            .expect("credential admission was cancelled")
    }

    #[sqlx_test]
    async fn credential_before_inventory_reserves_the_only_slot(pool: PgPool) {
        let explorer = MockEndpointExplorer::default();
        let work = inventory(&explorer);
        let blocker = explorer.block_next_exploration();
        let (credential, admission, finished) = credential_admission();
        let mut worker = PeriodicEndpointExplorer::start(service(pool, explorer.clone()), 1);
        worker.configure(Some(ProbeBatch::new(vec![credential, work])));

        let permit = admitted(admission).await;
        assert_eq!(explorer.explore_endpoint_call_count(), 0);
        drop((permit, finished));

        blocker.wait_until_started().await;
        blocker.release();
        assert_eq!(worker.finish_batch().await.unwrap().len(), 1);
        worker.stop().await;
    }

    #[sqlx_test]
    async fn inventory_before_credential_reserves_the_only_slot(pool: PgPool) {
        let explorer = MockEndpointExplorer::default();
        let work = inventory(&explorer);
        let blocker = explorer.block_next_exploration();
        let (credential, mut admission, finished) = credential_admission();
        let mut worker = PeriodicEndpointExplorer::start(service(pool, explorer), 1);
        worker.configure(Some(ProbeBatch::new(vec![work, credential])));

        blocker.wait_until_started().await;
        assert!(matches!(
            admission.try_recv(),
            Err(oneshot::error::TryRecvError::Empty)
        ));
        blocker.release();

        let permit = admitted(admission).await;
        assert_eq!(worker.take_completed().0.len(), 1);
        drop((permit, finished));
        worker.stop().await;
    }

    #[sqlx_test]
    async fn inventory_and_credentials_overlap_within_the_shared_limit(pool: PgPool) {
        let explorer = MockEndpointExplorer::default();
        let work = inventory(&explorer);
        let blocker = explorer.block_next_exploration();
        let (first, first_admission, first_finished) = credential_admission();
        let (second, mut second_admission, second_finished) = credential_admission();
        let mut worker = PeriodicEndpointExplorer::start(service(pool, explorer), 2);
        worker.configure(Some(ProbeBatch::new(vec![work, first, second])));

        blocker.wait_until_started().await;
        let first_permit = admitted(first_admission).await;
        assert!(matches!(
            second_admission.try_recv(),
            Err(oneshot::error::TryRecvError::Empty)
        ));
        let (completed, in_flight) = worker.take_completed();
        assert!(completed.is_empty());
        assert_eq!(in_flight, HashSet::from(["192.0.2.1".parse().unwrap()]));

        drop((first_permit, first_finished));
        let second_permit = admitted(second_admission).await;
        assert!(worker.take_completed().0.is_empty());
        drop((second_permit, second_finished));
        blocker.release();
        assert_eq!(worker.finish_batch().await.unwrap().len(), 1);
        worker.stop().await;
    }

    #[sqlx_test]
    async fn cancelled_admission_does_not_block_following_work(pool: PgPool) {
        let explorer = MockEndpointExplorer::default();
        let work = inventory(&explorer);
        let blocker = explorer.block_next_exploration();
        let (cancelled, cancelled_admission, cancelled_finished) = credential_admission();
        let (next, next_admission, next_finished) = credential_admission();
        let mut worker = PeriodicEndpointExplorer::start(service(pool, explorer), 1);
        worker.configure(Some(ProbeBatch::new(vec![work, cancelled, next])));

        blocker.wait_until_started().await;
        drop((cancelled_admission, cancelled_finished));
        blocker.release();
        let permit = admitted(next_admission).await;
        assert_eq!(worker.take_completed().0.len(), 1);
        drop((permit, next_finished));
        worker.stop().await;
    }

    #[sqlx_test]
    async fn cancelled_foreground_operation_releases_its_reserved_slot(pool: PgPool) {
        let (first, first_admission, first_finished) = credential_admission();
        let (next, mut next_admission, next_finished) = credential_admission();
        let mut worker =
            PeriodicEndpointExplorer::start(service(pool, MockEndpointExplorer::default()), 1);
        worker.configure(Some(ProbeBatch::new(vec![first, next])));

        let permit = admitted(first_admission).await;
        assert!(matches!(
            next_admission.try_recv(),
            Err(oneshot::error::TryRecvError::Empty)
        ));
        // Dropping the scoped operation drops both its permit and completion sender.
        drop((permit, first_finished));
        let permit = admitted(next_admission).await;
        drop((permit, next_finished));
        worker.stop().await;
    }

    #[sqlx_test]
    async fn replacing_pending_batch_cancels_unadmitted_foreground_work(pool: PgPool) {
        let explorer = MockEndpointExplorer::default();
        let work = inventory(&explorer);
        let blocker = explorer.block_next_exploration();
        let (cancelled, cancelled_admission, cancelled_finished) = credential_admission();
        let (replacement, replacement_admission, replacement_finished) = credential_admission();
        let mut worker = PeriodicEndpointExplorer::start(service(pool, explorer), 1);
        worker.configure(Some(ProbeBatch::new(vec![work, cancelled])));

        blocker.wait_until_started().await;
        worker.configure(Some(ProbeBatch::new(vec![replacement])));
        assert!(cancelled_admission.await.is_err());
        drop(cancelled_finished);
        blocker.release();
        let permit = admitted(replacement_admission).await;
        drop((permit, replacement_finished));
        worker.stop().await;
    }

    #[sqlx_test]
    async fn claimed_inventory_endpoint_does_not_block_credential_admission(pool: PgPool) {
        let explorer = MockEndpointExplorer::default();
        let work = inventory(&explorer);
        let service = service(pool, explorer.clone());
        let guard = service
            .try_claim_endpoint("192.0.2.1".parse().unwrap())
            .unwrap();
        let (credential, admission, finished) = credential_admission();
        let mut worker = PeriodicEndpointExplorer::start(service, 1);
        worker.configure(Some(ProbeBatch::new(vec![work, credential])));

        let permit = admitted(admission).await;
        assert_eq!(explorer.explore_endpoint_call_count(), 0);
        let (completed, in_flight) = worker.take_completed();
        assert!(completed.is_empty());
        assert!(in_flight.is_empty());
        drop((permit, finished, guard));
        worker.stop().await;
    }
}
