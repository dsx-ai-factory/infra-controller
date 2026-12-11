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

//! Publishes each machine's last attestation message to
//! `{topic_prefix}/{machineId}/attestation`, and sends them again on the
//! managed-host republish interval.

use std::sync::Arc;
use std::time::Duration;

use carbide_instrument::Instrumentation;
use carbide_mqtt_common::hook::{MqttPublisher, publish_with_deadline};
use carbide_mqtt_common::metrics::{MqttHookMetrics, PublishComponent};
use carbide_utils::managed_loop::{LoopManager, ManagedLoopIteration};
use carbide_uuid::machine::MachineId;
use chrono::{DateTime, Utc};
use db::TransactionVending as _;
use db::work_lock_manager::{AcquireLockError, WorkLock, WorkLockManagerHandle};
use model::attestation_message::{AttestationMessage, AttesterOutcome};
use tokio::task::JoinSet;
use tokio::time::{Instant, MissedTickBehavior};
use tokio_util::sync::CancellationToken;

use crate::cfg::file::PeriodicStateRepublishConfig;
use crate::mqtt_state_change_hook::republisher::pacing_ticker;

const PUBLISH_WORK_KEY: &str = "attestation_publisher::iteration";
const REPUBLISH_WORK_KEY: &str = "attestation_republisher::iteration";
const PUBLISH_INTERVAL: Duration = Duration::from_secs(5);
const PAGE_SIZE: i64 = 100;
/// The event bus MQTT client's packet limit, in bytes.
pub(crate) const MAX_PACKET_SIZE: usize = 256 * 1024;
/// Leaves room in a packet for the topic and the MQTT header.
const MAX_PAYLOAD_SIZE: usize = MAX_PACKET_SIZE - 1024;
const MAX_TEXT_SIZE: usize = 1024;
const TRUNCATED: &str = "[truncated]";

pub(crate) struct AttestationPublisher<P: MqttPublisher> {
    instrumentation: Instrumentation,
    publisher: P,
    db_pool: sqlx::PgPool,
    work_lock_manager_handle: WorkLockManagerHandle,
    topic_prefix: String,
    publish_timeout: Duration,
    republish: PeriodicStateRepublishConfig,
    metrics: MqttHookMetrics,
    republish_metrics: MqttHookMetrics,
}

pub(crate) struct AttestationPublisherParams {
    pub(crate) instrumentation: Instrumentation,
    pub(crate) db_pool: sqlx::PgPool,
    pub(crate) work_lock_manager_handle: WorkLockManagerHandle,
    pub(crate) topic_prefix: String,
    pub(crate) publish_timeout: Duration,
    pub(crate) republish: PeriodicStateRepublishConfig,
}

impl<P: MqttPublisher> AttestationPublisher<P> {
    pub(crate) fn new(publisher: P, params: AttestationPublisherParams) -> Self {
        let metrics = |component| {
            MqttHookMetrics::without_queue_depth(component, params.instrumentation.clone())
        };
        Self {
            metrics: metrics(PublishComponent::Attestation),
            republish_metrics: metrics(PublishComponent::AttestationRepublish),
            instrumentation: params.instrumentation,
            publisher,
            db_pool: params.db_pool,
            work_lock_manager_handle: params.work_lock_manager_handle,
            topic_prefix: params.topic_prefix,
            publish_timeout: params.publish_timeout,
            republish: params.republish,
        }
    }

    /// Spawns the publish loop, and the republish loop when republishing is
    /// enabled.
    pub(crate) fn start(
        self,
        join_set: &mut JoinSet<()>,
        cancel_token: CancellationToken,
    ) -> std::io::Result<()> {
        let this = Arc::new(self);
        tracing::info!(
            republish = this.republish.enabled,
            "Starting attestation message publisher"
        );
        let publisher = this.clone();
        let token = cancel_token.clone();
        join_set
            .build_task()
            .name("attestation_publisher")
            .spawn(async move { publisher.run_publish(token).await })?;
        if this.republish.enabled {
            join_set
                .build_task()
                .name("attestation_republisher")
                .spawn(async move { this.run_republish(cancel_token).await })?;
        }
        Ok(())
    }

    async fn run_publish(&self, cancel_token: CancellationToken) {
        let mut ticker = tokio::time::interval(PUBLISH_INTERVAL);
        ticker.set_missed_tick_behavior(MissedTickBehavior::Skip);
        loop {
            tokio::select! {
                _ = ticker.tick() => {}
                _ = cancel_token.cancelled() => return,
            }
            let result = self.publish_new(&cancel_token).await;
            self.instrumentation.emit(ManagedLoopIteration::from_result(
                LoopManager::AttestationPublisher,
                &result,
            ));
        }
    }

    async fn run_republish(&self, cancel_token: CancellationToken) {
        let mut ticker = tokio::time::interval(self.republish.publish_interval());
        ticker.set_missed_tick_behavior(MissedTickBehavior::Skip);
        loop {
            tokio::select! {
                _ = ticker.tick() => {}
                _ = cancel_token.cancelled() => return,
            }
            let result = self.republish_current(&cancel_token).await;
            self.instrumentation.emit(ManagedLoopIteration::from_result(
                LoopManager::AttestationRepublisher,
                &result,
            ));
        }
    }

    /// Publishes every message whose revision has not been published. A
    /// message that fails to publish is tried again on the next pass.
    async fn publish_new(&self, cancel_token: &CancellationToken) -> eyre::Result<()> {
        let Some(_lock) = self.try_lock(PUBLISH_WORK_KEY).await? else {
            return Ok(());
        };
        let mut after: Option<(MachineId, DateTime<Utc>)> = None;
        loop {
            let messages = db::attestation::message::find_unpublished(
                &self.db_pool,
                after.as_ref().map(|(id, created_at)| (id, *created_at)),
                PAGE_SIZE,
            )
            .await?;
            let Some(last) = messages.last() else {
                return Ok(());
            };
            after = Some((last.machine_id, last.machine_created_at));
            for message in messages {
                if cancel_token.is_cancelled() {
                    return Ok(());
                }
                if self.publish(&message, &self.metrics).await {
                    let mut txn = self.db_pool.txn_begin().await?;
                    db::attestation::message::mark_published(txn.as_mut(), &message).await?;
                    txn.commit().await?;
                }
            }
        }
    }

    /// Sends the last message of every machine that still exists again.
    async fn republish_current(&self, cancel_token: &CancellationToken) -> eyre::Result<()> {
        let Some(_lock) = self.try_lock(REPUBLISH_WORK_KEY).await? else {
            return Ok(());
        };
        let mut pacing = pacing_ticker(self.republish.max_publishes_per_second);
        let mut after: Option<MachineId> = None;
        let mut published = 0usize;
        'sweep: loop {
            let messages =
                db::attestation::message::find_current(&self.db_pool, after.as_ref(), PAGE_SIZE)
                    .await?;
            let Some(last) = messages.last() else {
                break;
            };
            after = Some(last.machine_id);
            for message in messages {
                if cancel_token.is_cancelled() {
                    break 'sweep;
                }
                self.publish(&message, &self.republish_metrics).await;
                published += 1;
                if let Some(ticker) = &mut pacing {
                    tokio::select! {
                        _ = ticker.tick() => {}
                        _ = cancel_token.cancelled() => break 'sweep,
                    }
                }
            }
        }
        tracing::info!(
            published_machine_count = published,
            "Attestation message republish sweep complete"
        );
        Ok(())
    }

    /// `None` when another API replica holds the lock.
    async fn try_lock(&self, key: &'static str) -> eyre::Result<Option<WorkLock>> {
        match self
            .work_lock_manager_handle
            .try_acquire_lock(key.into())
            .await
        {
            Ok(lock) => Ok(Some(lock)),
            Err(AcquireLockError::WorkAlreadyLocked(_)) => Ok(None),
            Err(e) => Err(eyre::Report::new(e).wrap_err(format!("unable to acquire lock `{key}`"))),
        }
    }

    /// Returns false when the publish failed and should be tried again. A
    /// message that cannot be published is dropped with a log.
    async fn publish(&self, message: &AttestationMessage, metrics: &MqttHookMetrics) -> bool {
        let topic = format!("{}/{}/attestation", self.topic_prefix, message.machine_id);
        let machine_id = message.machine_id.to_string();
        match payload(message) {
            Ok(payload) => {
                let deadline = Instant::now() + self.publish_timeout;
                publish_with_deadline(
                    &self.publisher,
                    &topic,
                    &machine_id,
                    payload,
                    deadline,
                    metrics,
                )
                .await
            }
            Err(error) => {
                metrics.record_state_change_serialization_error(topic, machine_id, error);
                true
            }
        }
    }
}

/// The message as published, with long texts cut. An error when it does not
/// fit in a packet.
fn payload(message: &AttestationMessage) -> Result<Vec<u8>, String> {
    let mut message = message.clone();
    if let Some(waiver) = &mut message.state.standing_waiver {
        cut(&mut waiver.reason);
    }
    for alert in &mut message.state.health_alerts {
        cut(&mut alert.message);
        if let Some(text) = &mut alert.tenant_message {
            cut(text);
        }
    }
    for attester in &mut message.state.attesters {
        if let Some(result) = &mut attester.result
            && let AttesterOutcome::Failed(failure) = &mut result.outcome
        {
            failure.text_truncated = cut(&mut failure.text);
        }
    }
    let payload = serde_json::to_vec(&message).map_err(|e| e.to_string())?;
    if payload.len() > MAX_PAYLOAD_SIZE {
        return Err(format!(
            "message is {} bytes, over the {MAX_PAYLOAD_SIZE} byte limit",
            payload.len()
        ));
    }
    Ok(payload)
}

/// Cuts `text` to `MAX_TEXT_SIZE` bytes, ending with `[truncated]`. Returns
/// whether it was cut.
fn cut(text: &mut String) -> bool {
    if text.len() <= MAX_TEXT_SIZE {
        return false;
    }
    let mut end = MAX_TEXT_SIZE - TRUNCATED.len();
    while !text.is_char_boundary(end) {
        end -= 1;
    }
    text.truncate(end);
    text.push_str(TRUNCATED);
    true
}

#[cfg(test)]
mod tests {
    use std::sync::atomic::{AtomicBool, Ordering};

    use carbide_test_support::value_scenarios;
    use carbide_uuid::machine::{MachineIdSource, MachineType};
    use model::attestation::spdm::{
        AttestationStandingWaiver, SpdmAttestationStatus, SpdmFailureCategory,
    };
    use model::attestation_message::{
        AttesterEntry, AttesterFailure, AttesterResult, MachineAttestationState, WhatChanged,
    };
    use model::machine::ManagedHostState;
    use mqttea::MqtteaClientError;

    use super::*;

    fn machine_id() -> MachineId {
        MachineId::new(
            MachineIdSource::ProductBoardChassisSerial,
            [0; 32],
            MachineType::Host,
        )
    }

    fn failed(attester_id: String, text: String) -> AttestationMessage {
        AttestationMessage {
            machine_id: machine_id(),
            machine_created_at: Utc::now(),
            revision: 1,
            updated_at: Utc::now(),
            what_changed: WhatChanged::SpdmEnabled,
            state: MachineAttestationState {
                status: SpdmAttestationStatus::Failed,
                not_attested_reason: None,
                standing_waiver: None,
                scheduling_decision: None,
                health_alerts: Vec::new(),
                attesters: vec![AttesterEntry {
                    attester_id,
                    firmware_version: None,
                    result: Some(AttesterResult {
                        job_id: uuid::Uuid::nil(),
                        started_at: Utc::now(),
                        completed_at: None,
                        outcome: AttesterOutcome::Failed(AttesterFailure {
                            category: SpdmFailureCategory::Evidence,
                            reason: None,
                            text,
                            text_truncated: false,
                        }),
                        operator_request: None,
                    }),
                    unfinished_job: None,
                }],
            },
        }
    }

    #[test]
    fn payload_cuts_long_failure_texts() {
        value_scenarios!(run = |text: String| {
            let payload = payload(&failed("GPU_0".to_string(), text)).unwrap();
            let message: AttestationMessage = serde_json::from_slice(&payload).unwrap();
            match message.state.attesters[0].result.as_ref().map(|r| &r.outcome) {
                Some(AttesterOutcome::Failed(failure)) => (failure.text.clone(), failure.text_truncated),
                outcome => panic!("unexpected outcome {outcome:?}"),
            }
        };
            "failure text" {
                "a".repeat(MAX_TEXT_SIZE) => ("a".repeat(MAX_TEXT_SIZE), false),
                "a".repeat(MAX_TEXT_SIZE + 1) => (
                    format!("{}{TRUNCATED}", "a".repeat(MAX_TEXT_SIZE - TRUNCATED.len())),
                    true,
                ),
                "é".repeat(MAX_TEXT_SIZE) => (
                    format!("{}{TRUNCATED}", "é".repeat((MAX_TEXT_SIZE - TRUNCATED.len()) / 2)),
                    true,
                ),
            }
        );
    }

    #[test]
    fn payload_cuts_a_long_standing_waiver_reason() {
        let mut message = failed("GPU_0".to_string(), String::new());
        message.state.standing_waiver = Some(AttestationStandingWaiver {
            set_by: "admin".to_string(),
            set_at: Utc::now(),
            reason: "a".repeat(MAX_PACKET_SIZE),
        });
        let payload = payload(&message).unwrap();
        let message: AttestationMessage = serde_json::from_slice(&payload).unwrap();
        assert_eq!(
            message.state.standing_waiver.unwrap().reason,
            format!("{}{TRUNCATED}", "a".repeat(MAX_TEXT_SIZE - TRUNCATED.len()))
        );
    }

    #[test]
    fn payload_rejects_a_message_over_the_packet_limit() {
        let message = failed("a".repeat(MAX_PACKET_SIZE), String::new());
        assert!(payload(&message).unwrap_err().contains("byte limit"));
    }

    /// Fails its first publish, then forwards each published topic.
    struct FailOncePublisher {
        failed: AtomicBool,
        sender: tokio::sync::mpsc::UnboundedSender<String>,
    }

    #[async_trait::async_trait]
    impl MqttPublisher for FailOncePublisher {
        async fn publish(&self, topic: &str, _: Vec<u8>) -> Result<(), MqtteaClientError> {
            if !self.failed.swap(true, Ordering::SeqCst) {
                return Err(MqtteaClientError::UnregisteredType("test".to_string()));
            }
            let _ = self.sender.send(topic.to_string());
            Ok(())
        }
    }

    #[crate::sqlx_test]
    async fn a_failed_publish_is_tried_again(pool: sqlx::PgPool) -> eyre::Result<()> {
        let machine_id = machine_id();
        let mut txn = pool.txn_begin().await?;
        db::machine::create(
            txn.as_mut(),
            None,
            &machine_id,
            ManagedHostState::Ready,
            None,
            2,
        )
        .await?;
        db::attestation::message::record(
            txn.as_mut(),
            &machine_id,
            WhatChanged::SpdmEnabled,
            Vec::new(),
        )
        .await?;
        txn.commit().await?;

        let mut join_set = JoinSet::new();
        let work_lock_manager_handle = db::work_lock_manager::start(
            &mut join_set,
            pool.clone(),
            Default::default(),
            Instrumentation::noop(),
        )
        .await?;
        let (sender, mut receiver) = tokio::sync::mpsc::unbounded_channel();
        let publisher = AttestationPublisher::new(
            FailOncePublisher {
                failed: AtomicBool::new(false),
                sender,
            },
            AttestationPublisherParams {
                instrumentation: Instrumentation::noop(),
                db_pool: pool.clone(),
                work_lock_manager_handle,
                topic_prefix: "NICO/v1/machine".to_string(),
                publish_timeout: Duration::from_secs(1),
                republish: PeriodicStateRepublishConfig::default(),
            },
        );
        let cancel_token = CancellationToken::new();
        let unpublished = || db::attestation::message::find_unpublished(&pool, None, 10);

        publisher.publish_new(&cancel_token).await?;
        assert!(receiver.try_recv().is_err());
        assert_eq!(
            unpublished().await?.len(),
            1,
            "a failed publish stays unpublished"
        );

        publisher.publish_new(&cancel_token).await?;
        assert_eq!(
            receiver.try_recv()?,
            format!("NICO/v1/machine/{machine_id}/attestation")
        );
        assert!(unpublished().await?.is_empty());

        publisher.publish_new(&cancel_token).await?;
        assert!(
            receiver.try_recv().is_err(),
            "a published revision is not sent again"
        );

        join_set.shutdown().await;
        Ok(())
    }
}
