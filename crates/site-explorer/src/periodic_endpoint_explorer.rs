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
use std::net::IpAddr;
use std::sync::{Arc, Mutex};
use std::time::Instant;

use futures_util::StreamExt;
use futures_util::stream::FuturesUnordered;
use tokio::sync::Notify;
use tokio::task::JoinHandle;
use tracing::Instrument;
use tracing::instrument::WithSubscriber;

use super::endpoint_exploration_service::EndpointExplorationTaskResult;
#[cfg(feature = "test-support")]
use super::errors::{SiteExplorerError, SiteExplorerResult};
use super::{Endpoint, EndpointExplorationService, SiteWideBmcPassword};

pub(super) struct ProbeBatch {
    endpoints: VecDeque<Endpoint>,
    context: Arc<ProbeContext>,
}

struct ProbeContext {
    password: SiteWideBmcPassword,
    queued_at: Instant,
    span: tracing::Span,
}

impl ProbeBatch {
    pub(super) fn new(endpoints: Vec<Endpoint>, password: SiteWideBmcPassword) -> Self {
        Self {
            endpoints: endpoints.into(),
            context: Arc::new(ProbeContext {
                password,
                queued_at: Instant::now(),
                span: tracing::Span::current(),
            }),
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
        let task =
            tokio::spawn(Self::run(shared.clone(), service, concurrency).with_current_subscriber());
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

    pub(super) fn take_completed(&self) -> (Vec<EndpointExplorationTaskResult>, HashSet<IpAddr>) {
        let mut state = self.shared.state.lock().unwrap();
        (
            std::mem::take(&mut state.completed),
            state.in_flight.clone(),
        )
    }

    /// Replace queued probes. An empty configuration pauses admission while
    /// active probes retain their endpoint claims for suppression processing.
    pub(super) fn configure(&self, batch: Option<ProbeBatch>) {
        self.shared.state.lock().unwrap().pending =
            batch.filter(|batch| !batch.endpoints.is_empty());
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
                    return Err(SiteExplorerError::internal(format!(
                        "Periodic endpoint explorer stopped: {result:?}"
                    )));
                }
            }
        }
    }

    async fn run(
        shared: Arc<Shared>,
        service: Arc<EndpointExplorationService>,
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
                    let Some(endpoint) = batch.endpoints.pop_front() else {
                        state.pending = None;
                        #[cfg(feature = "test-support")]
                        shared.progress.notify_one();
                        break;
                    };
                    let context = batch.context.clone();
                    let address = endpoint.target.ip();
                    let Some(guard) = service.try_claim_endpoint(address) else {
                        tracing::info!(
                            bmc_ip_address = %address,
                            "Skipping periodic endpoint exploration; endpoint already in progress"
                        );
                        continue;
                    };
                    state.in_flight.insert(address);
                    let span = context.span.clone();
                    let service = &service;
                    probes.push(
                        async move {
                            service
                                .probe_endpoint(
                                    endpoint,
                                    guard,
                                    context.queued_at,
                                    &context.password,
                                )
                                .await
                        }
                        .instrument(span),
                    );
                }
            }

            tokio::select! {
                _ = shared.configured.notified() => {}
                Some(result) = probes.next() => {
                    let mut state = shared.state.lock().unwrap();
                    state.in_flight.remove(&result.endpoint.target.ip());
                    state.completed.push(result);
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
