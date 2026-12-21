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

//! State Controller implementation for Racks.

use carbide_uuid::rack::{RackId, RackProfileId};
use db::db_read::AsDbReader;
use db::machine;
use model::machine::StableHostMachine;
use model::machine::machine_search_config::MachineSearchConfig;
use model::rack::Rack;
use model::rack_type::{RackCapabilitiesSet, RackProfile};
use state_controller::state_handler::{StateHandlerContext, StateHandlerError};

use crate::context::RackStateHandlerContextObjects;

mod component_inventory;
pub mod config;
pub mod context;
pub mod created;
pub mod deleting;
pub mod discovering;
pub mod error_state;
mod firmware_health;
pub mod firmware_object;
pub mod handler;
pub mod io;
pub mod metrics;
pub mod ready;
pub mod write_ops;

/// Loads stable hosts whose `machines.rack_id` matches the rack.
pub(crate) async fn get_machines_from_rack(
    rack: &Rack,
    db: &mut impl AsDbReader,
) -> Result<Vec<StableHostMachine>, StateHandlerError> {
    let search_cfg = MachineSearchConfig {
        rack_id: Some(rack.id.clone()),
        ..Default::default()
    };

    let machine_ids = machine::find_machine_ids(db.as_db_reader(), search_cfg).await?;
    let machines = machine::find(
        db.as_db_reader(),
        db::ObjectFilter::List(&machine_ids),
        MachineSearchConfig::default(),
    )
    .await?;

    Ok(machines)
}

/// Resolves the `RackProfile` for a rack by looking up its `rack_profile_id`
/// from the runtime config. Returns `None` with a log message if the rack has
/// no `rack_profile_id` or the profile is unknown.
pub(crate) fn resolve_profile<'a>(
    id: &RackId,
    rack_profile_id: Option<&RackProfileId>,
    ctx: &'a StateHandlerContext<'_, RackStateHandlerContextObjects>,
) -> Option<&'a RackProfile> {
    let rack_profile_id = match rack_profile_id {
        Some(rc) => rc,
        None => {
            tracing::info!(
                rack_id = %id,
                "Rack has no rack_profile_id configured",
            );
            return None;
        }
    };

    match ctx
        .services
        .site_config
        .rack_profiles
        .get(rack_profile_id.as_str())
    {
        Some(profile) => Some(profile),
        None => {
            tracing::warn!(
                rack_id = %id,
                rack_profile_id = %rack_profile_id,
                "Rack has unknown rack_profile_id",
            );
            None
        }
    }
}

/// Resolves the `RackCapabilitiesSet` for a rack. Convenience wrapper around
/// `resolve_profile` for callers that only need device counts.
pub(crate) fn resolve_capabilities<'a>(
    id: &RackId,
    rack_profile_id: Option<&RackProfileId>,
    ctx: &'a StateHandlerContext<'_, RackStateHandlerContextObjects>,
) -> Option<&'a RackCapabilitiesSet> {
    resolve_profile(id, rack_profile_id, ctx).map(|p| &p.rack_capabilities)
}

#[cfg(test)]
mod tests {
    use carbide_test_harness::prelude::{sqlx_test, sqlx_testing};
    use carbide_uuid::machine::{MachineId, MachineIdSource, MachineType};
    use db::db_read::PgPoolReader;
    use model::expected_machine::ExpectedMachineData;
    use model::machine::{CURRENT_STATE_MODEL_VERSION, ManagedHostState};
    use model::rack::RackConfig;

    use super::*;

    #[sqlx_test]
    async fn rack_lookup_returns_only_its_stable_hosts(pool: sqlx::PgPool) -> eyre::Result<()> {
        // Hide the concrete pool type so this call also checks the reader bound.
        fn reader(pool: sqlx::PgPool) -> impl AsDbReader {
            PgPoolReader::from(pool)
        }

        let mut conn = pool.acquire().await?;
        let rack_id = RackId::new("rack-a".to_string());
        let rack =
            db::rack::create(&mut conn, &rack_id, None, &RackConfig::default(), None).await?;
        let machine_id =
            |seed, ty| MachineId::new(MachineIdSource::ProductBoardChassisSerial, [seed; 32], ty);
        let member = machine_id(1, MachineType::Host);
        for (id, rack_id) in [
            (member, Some(&rack.id)),
            (machine_id(2, MachineType::Host), None),
            (machine_id(3, MachineType::PredictedHost), Some(&rack.id)),
        ] {
            machine::create(
                &mut conn,
                None,
                &id,
                ManagedHostState::Created,
                Some(&ExpectedMachineData {
                    rack_id: rack_id.cloned(),
                    ..Default::default()
                }),
                CURRENT_STATE_MODEL_VERSION,
            )
            .await?;
        }
        drop(conn);

        let hosts = get_machines_from_rack(&rack, &mut reader(pool)).await?;
        assert_eq!(
            hosts
                .iter()
                .map(|host| *host.id.as_machine_id())
                .collect::<Vec<_>>(),
            [member]
        );
        Ok(())
    }
}
