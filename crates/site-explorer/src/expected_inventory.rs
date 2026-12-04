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
use std::collections::HashMap;

use model::expected_machine::ExpectedMachine;
use model::expected_power_shelf::ExpectedPowerShelf;
use model::expected_switch::ExpectedSwitch;
use sqlx::PgPool;

use crate::errors::SiteExplorerResult;

/// Expected machines, switches, and power shelves loaded for one exploration run.
pub(crate) struct ExpectedInventory {
    pub(crate) machines: Vec<ExpectedMachine>,
    pub(crate) switches: Vec<ExpectedSwitch>,
    pub(crate) power_shelves: Vec<ExpectedPowerShelf>,
}

impl ExpectedInventory {
    pub(crate) async fn load(database_connection: &PgPool) -> SiteExplorerResult<Self> {
        let machines = db::expected_machine::find_all(database_connection).await?;
        let switches = db::expected_switch::find_all(database_connection).await?;
        let power_shelves = db::expected_power_shelf::find_all(database_connection).await?;
        Ok(Self {
            machines,
            switches,
            power_shelves,
        })
    }

    pub(crate) async fn load_sku_device_types(
        &self,
        database_connection: impl db::db_read::DbReader<'_>,
    ) -> SiteExplorerResult<HashMap<String, Option<String>>> {
        let sku_ids = self
            .machines
            .iter()
            .filter_map(|machine| machine.data.sku_id.as_deref())
            .collect::<Vec<_>>();
        let skus = db::sku::find(database_connection, &sku_ids).await?;
        Ok(skus
            .into_iter()
            .map(|sku| (sku.id, sku.device_type))
            .collect())
    }
}
