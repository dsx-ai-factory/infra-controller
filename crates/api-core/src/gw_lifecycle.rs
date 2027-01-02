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

//! The lifecycle GW objects share. An object is pending until every DPU that renders it reports
//! it staged, and error when one of them reports that HBN refused it. One state controller runs
//! per kind of object; the kind supplies its table and the DPUs that render an object.

use std::marker::PhantomData;
use std::time::Duration;

use carbide_uuid::machine::DpuMachineId;
use carbide_uuid::vpc::VpcId;
use chrono::{DateTime, SecondsFormat, Utc};
use config_version::{ConfigVersion, Versioned};
use db::db_read::DbReader;
use db::{ConditionalWrite, ControllerStateNotCurrent, DatabaseError, TransactionVending as _};
use model::StateSla;
use model::controller_outcome::PersistentStateHandlerOutcome;
use model::gw_object::{GwObjectKind, GwObjectState};
use model::gw_slot::GwSlotKind;
use sqlx::{PgConnection, PgPool};
use state_controller::controller::Enqueuer;
use state_controller::io::StateControllerIO;
use state_controller::metrics::NoopMetricsEmitter;
use state_controller::state_handler::{
    StateHandler, StateHandlerContext, StateHandlerContextObjects, StateHandlerError,
    StateHandlerOutcome,
};

use crate::cfg::file::{CarbideConfig, PublicIpPlacement};

/// How long an object may stay pending before it counts as late.
const PENDING_SLA: Duration = Duration::from_secs(5 * 60);
/// How long the DPUs may take to drop a deleted object before it counts as late.
const DELETING_SLA: Duration = Duration::from_secs(10 * 60);

/// The processor turns a wait that outlasts its SLA into an error around the handler's outcome.
/// The status keeps the reason the object waits for and says that it is late.
fn late(outcome: PersistentStateHandlerOutcome) -> PersistentStateHandlerOutcome {
    let PersistentStateHandlerOutcome::Error { err, source_ref } = outcome else {
        return outcome;
    };
    let above_sla = StateHandlerError::TimeInStateAboveSla {
        handler_outcome: String::new(),
    }
    .to_string();
    let err = match err.strip_prefix(&above_sla) {
        Some(waited) => match waited
            .strip_prefix("Wait(\"")
            .and_then(|reason| reason.strip_suffix("\")"))
        {
            Some(reason) => format!("{reason}, for longer than expected"),
            None => "taking longer than expected".to_string(),
        },
        None => err,
    };
    PersistentStateHandlerOutcome::Error { err, source_ref }
}

/// The states of a GW object. Each kind's own state type converts to and from it.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub(crate) enum Phase {
    Pending,
    Ready,
    Error,
    Deleting,
}

/// Where the site renders its GW objects.
#[derive(Clone, Debug, Default)]
pub(crate) struct Placement {
    pub(crate) public_ips: PublicIpPlacement,
    /// The site's GW DPUs, of every group.
    pub(crate) gw_dpus: Vec<DpuMachineId>,
}

impl Placement {
    pub(crate) fn from_config(config: &CarbideConfig) -> Self {
        Self {
            public_ips: config.public_ip_placement,
            // Core refuses to start with a GW DPU that is not a DPU.
            gw_dpus: config
                .gw_dpus
                .iter()
                .filter_map(|gw_dpu| DpuMachineId::try_from(gw_dpu.dpu_machine_id).ok())
                .collect(),
        }
    }

    /// The GW DPUs that render what sits on the VPC's internet slot: the configured GW DPUs that
    /// hold the slot, which are those of the VPC's group. A slot on a DPU that left the site
    /// configuration renders nothing.
    pub(crate) async fn internet_slot_holders(
        &self,
        txn: &mut PgConnection,
        vpc_id: VpcId,
    ) -> Result<Renderers, DatabaseError> {
        if self.gw_dpus.is_empty() {
            return Ok(Renderers::None("the site has no GW DPU".to_string()));
        }
        let holding: Vec<DpuMachineId> = db::gw_slot::find_for_vpc(txn, vpc_id)
            .await?
            .into_iter()
            .filter(|assignment| assignment.kind == GwSlotKind::Internet)
            .map(|assignment| assignment.gw_dpu_machine_id)
            .collect();
        let dpus: Vec<DpuMachineId> = self
            .gw_dpus
            .iter()
            .filter(|dpu| holding.contains(dpu))
            .copied()
            .collect();
        Ok(if dpus.is_empty() {
            Renderers::None("no GW DPU of the site holds an internet slot for its VPC".to_string())
        } else {
            Renderers::Dpus(dpus)
        })
    }
}

/// The DPUs that render an object, or why none does yet.
pub(crate) enum Renderers {
    Dpus(Vec<DpuMachineId>),
    None(String),
}

/// What one kind of GW object supplies to the shared lifecycle.
#[async_trait::async_trait]
pub(crate) trait GwKind: std::fmt::Debug + Send + Sync + 'static {
    type Id: std::fmt::Display
        + std::fmt::Debug
        + std::str::FromStr
        + Eq
        + std::hash::Hash
        + Send
        + Sync
        + Copy
        + Into<uuid::Uuid>
        + 'static;
    type Object: Send + Sync + 'static;
    type State: std::fmt::Debug + Send + Sync + Copy + Eq + From<Phase> + Into<Phase> + 'static;

    const KIND: GwObjectKind;
    const ITERATION_TABLE: &'static str;
    const QUEUE_TABLE: &'static str;
    const CONTROLLER_NAME: &'static str;

    async fn list(pool: &PgPool) -> Result<Vec<Self::Id>, DatabaseError>;
    async fn load<DB>(db: &mut DB, id: Self::Id) -> Result<Option<Self::Object>, DatabaseError>
    where
        DB: Send,
        for<'db> &'db mut DB: DbReader<'db>;
    fn state(object: &Self::Object) -> Versioned<Self::State>;
    /// The object's own version, which rises with each change its owner makes.
    fn config_version(object: &Self::Object) -> ConfigVersion;
    /// No DPU is meant to render the object, so nothing about it is late: an address reserved
    /// without a target, for example.
    fn idle(object: &Self::Object) -> bool;
    async fn write_state(
        txn: &mut PgConnection,
        id: Self::Id,
        expected: ConfigVersion,
        new: ConfigVersion,
        state: Self::State,
    ) -> Result<ConditionalWrite<(), ControllerStateNotCurrent>, DatabaseError>;
    async fn write_outcome(
        txn: &mut PgConnection,
        id: Self::Id,
        outcome: PersistentStateHandlerOutcome,
    ) -> Result<(), DatabaseError>;
    async fn renderers(
        placement: &Placement,
        txn: &mut PgConnection,
        object: &Self::Object,
    ) -> Result<Renderers, DatabaseError>;
    /// The owner deleted the object.
    fn deleted(object: &Self::Object) -> bool;
    /// What a deleted object still waits for before its row can go, or `None` once every DPU
    /// that rendered it dropped it.
    async fn drop_wait(
        txn: &mut PgConnection,
        object: &Self::Object,
    ) -> Result<Option<String>, DatabaseError>;
    async fn remove(txn: &mut PgConnection, id: Self::Id) -> Result<(), DatabaseError>;
}

#[derive(Debug)]
pub(crate) struct GwLifecycle<K> {
    placement: Placement,
    /// A DPU's report confirms an object for this long after the DPU last sent one.
    report_stale_after: Duration,
    kind: PhantomData<K>,
}

impl<K> Default for GwLifecycle<K> {
    fn default() -> Self {
        Self {
            placement: Placement::default(),
            report_stale_after: Duration::ZERO,
            kind: PhantomData,
        }
    }
}

/// What the reports of an object's renderers add up to.
struct Reported {
    /// `None` when the reports say nothing new: the object keeps its state.
    phase: Option<Phase>,
    reason: String,
}

impl<K: GwKind> GwLifecycle<K> {
    pub(crate) fn from_config(config: &CarbideConfig) -> Self {
        Self {
            placement: Placement::from_config(config),
            report_stale_after: config.gw_report_stale_after,
            kind: PhantomData,
        }
    }

    /// Reads the reports of the DPUs that render `object`. A DPU that has not reported the
    /// object holds it pending and an error from any DPU wins. A report older than
    /// `report_stale_after` says nothing new: the object keeps its state and reads as not
    /// confirmed since that report.
    async fn reported(
        &self,
        txn: &mut PgConnection,
        id: K::Id,
        object: &K::Object,
    ) -> Result<Reported, DatabaseError> {
        let dpus = match K::renderers(&self.placement, &mut *txn, object).await? {
            Renderers::Dpus(dpus) => dpus,
            Renderers::None(reason) => {
                return Ok(Reported {
                    phase: Some(Phase::Pending),
                    reason,
                });
            }
        };
        let reports = db::gw_object_report::find_for_object(&mut *txn, K::KIND, id.into()).await?;
        let now = Utc::now();
        let mut waiting: Option<String> = None;
        let mut quiet: Option<(DpuMachineId, DateTime<Utc>)> = None;
        for dpu in dpus {
            let Some(report) = reports.iter().find(|report| report.dpu_machine_id == dpu) else {
                waiting.get_or_insert_with(|| format!("DPU {dpu} has not reported it yet"));
                continue;
            };
            let age = now
                .signed_duration_since(report.reported_at)
                .to_std()
                .unwrap_or_default();
            if age > self.report_stale_after {
                if quiet.is_none_or(|(_, oldest)| report.reported_at < oldest) {
                    quiet = Some((dpu, report.reported_at));
                }
                continue;
            }
            match report.state {
                GwObjectState::Error => {
                    let reason = if report.message.is_empty() {
                        format!("DPU {dpu} reported an error")
                    } else {
                        format!("DPU {dpu}: {}", report.message)
                    };
                    return Ok(Reported {
                        phase: Some(Phase::Error),
                        reason,
                    });
                }
                GwObjectState::Pending => {
                    waiting.get_or_insert_with(|| {
                        if report.message.is_empty() {
                            format!("DPU {dpu} has not staged it yet")
                        } else {
                            format!("DPU {dpu}: {}", report.message)
                        }
                    });
                }
                GwObjectState::Ready => {}
            }
        }
        Ok(match (waiting, quiet) {
            (Some(reason), _) => Reported {
                phase: Some(Phase::Pending),
                reason,
            },
            (None, Some((dpu, since))) => Reported {
                phase: None,
                reason: format!(
                    "not confirmed since {}: DPU {dpu} stopped reporting",
                    since.to_rfc3339_opts(SecondsFormat::Secs, true)
                ),
            },
            (None, None) => Reported {
                phase: Some(Phase::Ready),
                reason: String::new(),
            },
        })
    }
}

/// Asks the controller of kind `K` to look at `ids` now and not at its next periodic pass. A
/// failure only delays them until that pass.
pub(crate) async fn wake<K: GwKind>(pool: &PgPool, ids: impl IntoIterator<Item = K::Id>) {
    let enqueuer = Enqueuer::<GwLifecycle<K>>::new(pool.clone());
    for id in ids {
        if let Err(error) = enqueuer.enqueue_object(&id).await {
            tracing::warn!(%error, object_id = %id, controller = K::CONTROLLER_NAME, "cannot wake the controller");
        }
    }
}

impl<K: GwKind> StateHandlerContextObjects for GwLifecycle<K> {
    type Services = PgPool;
    type ObjectMetrics = ();
}

#[async_trait::async_trait]
impl<K: GwKind> StateControllerIO for GwLifecycle<K> {
    type ObjectId = K::Id;
    type State = K::Object;
    type ControllerState = K::State;
    type MetricsEmitter = NoopMetricsEmitter;
    type ContextObjects = Self;

    const DB_ITERATION_ID_TABLE_NAME: &'static str = K::ITERATION_TABLE;
    const DB_QUEUED_OBJECTS_TABLE_NAME: &'static str = K::QUEUE_TABLE;
    const LOG_SPAN_CONTROLLER_NAME: &'static str = K::CONTROLLER_NAME;

    async fn list_objects(&self, pool: &PgPool) -> Result<Vec<K::Id>, DatabaseError> {
        K::list(pool).await
    }

    async fn load_object_state<DB>(
        &self,
        db: &mut DB,
        object_id: &K::Id,
    ) -> Result<Option<K::Object>, DatabaseError>
    where
        DB: Send,
        for<'db> &'db mut DB: DbReader<'db>,
    {
        K::load(db, *object_id).await
    }

    async fn load_controller_state(
        &self,
        _object_id: &K::Id,
        state: &K::Object,
    ) -> Result<Versioned<K::State>, DatabaseError> {
        Ok(K::state(state))
    }

    async fn persist_controller_state(
        &self,
        txn: &mut db::Transaction<'_>,
        object_id: &K::Id,
        old_version: ConfigVersion,
        new_version: ConfigVersion,
        new_state: &K::State,
    ) -> Result<ConditionalWrite<(), ControllerStateNotCurrent>, DatabaseError> {
        K::write_state(
            txn.as_pgconn(),
            *object_id,
            old_version,
            new_version,
            *new_state,
        )
        .await
    }

    async fn persist_state_history(
        &self,
        _txn: &mut PgConnection,
        _object_id: &K::Id,
        _new_version: ConfigVersion,
        _new_state: &K::State,
    ) -> Result<(), DatabaseError> {
        Ok(())
    }

    async fn persist_outcome(
        &self,
        txn: &mut PgConnection,
        object_id: &K::Id,
        outcome: PersistentStateHandlerOutcome,
    ) -> Result<(), DatabaseError> {
        K::write_outcome(txn, *object_id, late(outcome)).await
    }

    fn metric_state_names(state: &K::State) -> (&'static str, &'static str) {
        match (*state).into() {
            Phase::Pending => ("pending", ""),
            Phase::Ready => ("ready", ""),
            Phase::Error => ("error", ""),
            Phase::Deleting => ("deleting", ""),
        }
    }

    fn state_sla(&self, state: &Versioned<K::State>, object_state: &K::Object) -> StateSla {
        // A reserved address may sit pending for days before it gets a target. The time limit
        // starts again with each change its owner makes.
        let since = state
            .version
            .timestamp()
            .max(K::config_version(object_state).timestamp());
        let time_in_state = Utc::now()
            .signed_duration_since(since)
            .to_std()
            .unwrap_or_default();
        match state.value.into() {
            Phase::Pending if K::idle(object_state) => StateSla::no_sla(),
            Phase::Pending => StateSla::with_sla(PENDING_SLA, time_in_state),
            Phase::Deleting => StateSla::with_sla(DELETING_SLA, time_in_state),
            Phase::Ready | Phase::Error => StateSla::no_sla(),
        }
    }
}

#[async_trait::async_trait]
impl<K: GwKind> StateHandler for GwLifecycle<K> {
    type ObjectId = K::Id;
    type State = K::Object;
    type ControllerState = K::State;
    type ContextObjects = Self;

    async fn handle_object_state(
        &self,
        object_id: &K::Id,
        state: &mut K::Object,
        controller_state: &K::State,
        ctx: &mut StateHandlerContext<Self>,
    ) -> Result<StateHandlerOutcome<K::State>, StateHandlerError> {
        let current: Phase = (*controller_state).into();
        if current != Phase::Deleting && K::deleted(state) {
            return Ok(StateHandlerOutcome::transition(Phase::Deleting.into()));
        }
        let mut txn = ctx
            .services
            .txn_begin()
            .await
            .map_err(StateHandlerError::from_transaction)?;
        if current == Phase::Deleting {
            return Ok(match K::drop_wait(&mut txn, state).await? {
                Some(reason) => StateHandlerOutcome::wait(reason),
                None => {
                    K::remove(&mut txn, *object_id).await?;
                    StateHandlerOutcome::deleted()
                }
            }
            .with_txn(txn));
        }
        let Reported { phase, reason } = self.reported(&mut txn, *object_id, state).await?;
        Ok(match phase {
            Some(phase) if phase != current => StateHandlerOutcome::transition(phase.into()),
            _ if reason.is_empty() => StateHandlerOutcome::do_nothing(),
            _ => StateHandlerOutcome::wait(reason),
        }
        .with_txn(txn))
    }
}
