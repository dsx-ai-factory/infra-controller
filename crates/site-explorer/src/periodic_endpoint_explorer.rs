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
        endpoint: OwnedEndpoint,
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
            Self::run(shared.clone(), service, concurrency_limiter.clone(), concurrency)
                .with_current_subscriber(),
        );
        Self { shared, task: Some(task) }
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

    pub(super) fn take_completed(&self) -> (Vec<EndpointExplorationTaskResult>, HashSet<IpAddr>) {
        let mut state = self.shared.state.lock().unwrap();
        (std::mem::take(&mut state.completed), state.in_flight.clone())
    }

    /// Replace queued work. Foreground credential operations finish before a
    /// planning iteration returns, so a later pass replaces only queued probes.
    pub(super) fn configure(&self, batch: Option<ProbeBatch>) {
        self.shared.state.lock().unwrap().pending = batch.filter(|batch| !batch.work.is_empty());
        self.shared.configured.notify_one();
    }

    #[cfg(feature = "test-support")]
    pub(super) async fn finish_batch(&mut self) -> SiteExplorerResult<Vec<EndpointExplorationTaskResult>> {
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
                    let Some(batch) = state.pending.as_mut() else { break; };
                    let Some(work) = batch.work.pop_front() else {
                        state.pending = None;
                        #[cfg(feature = "test-support")]
                        shared.progress.notify_one();
                        break;
                    };
                    let queued_at = batch.queued_at;
                    let span = batch.span.clone();
                    if let PlannedWork::Inventory { endpoint, .. } = &work {
                        state.in_flight.insert(endpoint.target.ip());
                    }
                    let service = &service;
                    let limiter = &concurrency_limiter;
                    probes.push(async move {
                        match work {
                            PlannedWork::Inventory { endpoint, credentials } => {
                                let address = endpoint.target.ip();
                                let result = service.probe_endpoint(endpoint.as_endpoint(), limiter, queued_at, &credentials).await;
                                (Some(address), result)
                            }
                            PlannedWork::CredentialAdmission { admitted, finished } => {
                                let permit = limiter.clone().acquire_owned().await.expect("Semaphore can't be closed");
                                if admitted.send(permit).is_ok() {
                                    let _ = finished.await;
                                }
                                (None, None)
                            }
                        }
                    }.instrument(span));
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
        if let Some(task) = &self.task { task.abort(); }
    }
}
