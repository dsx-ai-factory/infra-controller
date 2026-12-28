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

//! Public IPs on the shared GW object lifecycle.

use carbide_uuid::machine::DpuMachineId;
use carbide_uuid::public_ip::PublicIpId;
use config_version::{ConfigVersion, Versioned};
use db::db_read::DbReader;
use db::{ConditionalWrite, ControllerStateNotCurrent, DatabaseError};
use model::controller_outcome::PersistentStateHandlerOutcome;
use model::gw_object::GwObjectKind;
use model::public_ip::{PublicIp, PublicIpState};
use sqlx::{PgConnection, PgPool};

use crate::cfg::file::PublicIpPlacement;
use crate::gw_lifecycle::{GwKind, GwLifecycle, Phase, Placement, Renderers};

pub(crate) type PublicIpLifecycle = GwLifecycle<PublicIpKind>;

#[derive(Debug)]
pub(crate) struct PublicIpKind;

/// Asks the public IP controller to look at `ids` now.
pub(crate) async fn wake(pool: &PgPool, ids: impl IntoIterator<Item = PublicIpId>) {
    crate::gw_lifecycle::wake::<PublicIpKind>(pool, ids).await;
}

impl From<Phase> for PublicIpState {
    fn from(phase: Phase) -> Self {
        match phase {
            Phase::Pending => Self::Pending,
            Phase::Ready => Self::Ready,
            Phase::Error => Self::Error,
            Phase::Deleting => Self::Deleting,
        }
    }
}

impl From<PublicIpState> for Phase {
    fn from(state: PublicIpState) -> Self {
        match state {
            PublicIpState::Pending => Self::Pending,
            PublicIpState::Ready => Self::Ready,
            PublicIpState::Error => Self::Error,
            PublicIpState::Deleting => Self::Deleting,
        }
    }
}

#[async_trait::async_trait]
impl GwKind for PublicIpKind {
    type Id = PublicIpId;
    type Object = PublicIp;
    type State = PublicIpState;

    const KIND: GwObjectKind = GwObjectKind::PublicIp;
    const ITERATION_TABLE: &'static str = "public_ips_controller_iteration_ids";
    const QUEUE_TABLE: &'static str = "public_ips_controller_queued_objects";
    const CONTROLLER_NAME: &'static str = "public_ip_controller";

    async fn list(pool: &PgPool) -> Result<Vec<PublicIpId>, DatabaseError> {
        db::public_ip::find_all_ids(pool).await
    }

    async fn load<DB>(db: &mut DB, id: PublicIpId) -> Result<Option<PublicIp>, DatabaseError>
    where
        DB: Send,
        for<'db> &'db mut DB: DbReader<'db>,
    {
        Ok(db::public_ip::find_by_ids(db, &[id]).await?.pop())
    }

    fn state(object: &PublicIp) -> Versioned<PublicIpState> {
        Versioned::new(object.controller_state, object.state_version)
    }

    fn config_version(object: &PublicIp) -> ConfigVersion {
        object.version
    }

    fn idle(object: &PublicIp) -> bool {
        object.config.target_instance_id.is_none() || !object.config.address.is_ipv4()
    }

    async fn write_state(
        txn: &mut PgConnection,
        id: PublicIpId,
        expected: ConfigVersion,
        new: ConfigVersion,
        state: PublicIpState,
    ) -> Result<ConditionalWrite<(), ControllerStateNotCurrent>, DatabaseError> {
        db::public_ip::try_update_state(txn, id, expected, new, state).await
    }

    async fn write_outcome(
        txn: &mut PgConnection,
        id: PublicIpId,
        outcome: PersistentStateHandlerOutcome,
    ) -> Result<(), DatabaseError> {
        db::public_ip::update_controller_state_outcome(txn, id, outcome).await
    }

    async fn renderers(
        placement: &Placement,
        txn: &mut PgConnection,
        object: &PublicIp,
    ) -> Result<Renderers, DatabaseError> {
        let Some(instance_id) = object.config.target_instance_id else {
            return Ok(Renderers::None("not attached to an instance".to_string()));
        };
        if !object.config.address.is_ipv4() {
            return Ok(Renderers::None(
                "only IPv4 public IPs are rendered".to_string(),
            ));
        }
        // The VPC took back an address it released. No DPU renders it until the DPU that had it
        // dropped it, or both would translate it for a while.
        if let Some(dpu) =
            db::public_address_hold::holding_dpu(&mut *txn, object.config.address, None).await?
        {
            return Ok(Renderers::None(format!(
                "waiting for DPU {dpu} to drop the address"
            )));
        }
        let vpc_id = object.config.vpc_id;
        if placement.public_ips == PublicIpPlacement::Gw {
            return placement.internet_slot_holders(txn, vpc_id).await;
        }
        let dpus: Vec<DpuMachineId> = db::tray_internet_link::find_for_vpc(txn, vpc_id)
            .await?
            .into_iter()
            .filter(|link| link.instance_id == instance_id)
            .map(|link| link.dpu_machine_id)
            .collect();
        Ok(if dpus.is_empty() {
            Renderers::None(format!(
                "instance {instance_id} has no internet link on its DPU yet"
            ))
        } else {
            Renderers::Dpus(dpus)
        })
    }

    fn deleted(object: &PublicIp) -> bool {
        object.deleted.is_some()
    }

    async fn drop_wait(
        txn: &mut PgConnection,
        object: &PublicIp,
    ) -> Result<Option<String>, DatabaseError> {
        let address = object.config.address;
        Ok(
            db::public_address_hold::holding_dpu(txn, address, Some(object.config.vpc_id))
                .await?
                .map(|dpu| format!("waiting for DPU {dpu} to drop {}", address.ip())),
        )
    }

    async fn remove(txn: &mut PgConnection, id: PublicIpId) -> Result<(), DatabaseError> {
        db::public_ip::delete(txn, id).await.map(|_| ())
    }
}
