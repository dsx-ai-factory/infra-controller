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

use std::collections::{BTreeMap, HashMap};

use carbide_uuid::nvlink::NvLinkLogicalPartitionId;
use carbide_uuid::rack::RackId;
use chrono::{DateTime, Utc};
use config_version::ConfigVersion;
use serde::{Deserialize, Serialize};
use sqlx::postgres::PgRow;
use sqlx::{FromRow, Row};

use crate::metadata::Metadata;
use crate::tenant::TenantOrganizationId;

#[derive(Clone, Debug, Default)]
pub struct NvLinkLogicalPartitionSearchFilter {
    pub name: Option<String>,
}

#[derive(Debug, Clone)]
pub struct NewLogicalPartition {
    pub id: NvLinkLogicalPartitionId,
    pub config: LogicalPartitionConfig,
}

#[derive(Debug, Clone, PartialEq, Deserialize)]
pub struct LogicalPartitionConfig {
    pub metadata: Metadata,
    pub tenant_organization_id: TenantOrganizationId,
}

#[derive(Debug, Serialize, Deserialize, Clone, PartialEq, Eq)]
pub struct LogicalPartitionName(String);

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "state", rename_all = "lowercase")]
pub enum LogicalPartitionState {
    Provisioning,
    Ready,
    Updating,
    Error,
    Deleting,
}

#[derive(Debug, Clone)]
pub struct LogicalPartition {
    pub id: NvLinkLogicalPartitionId,

    pub name: String,
    pub description: String,
    pub labels: HashMap<String, String>,
    pub tenant_organization_id: TenantOrganizationId,
    /// Multicast groups limits an admin set for this logical partition's physical
    /// partitions on single racks, applied when each is created. Racks absent here
    /// use the default.
    pub rack_multicast_groups_limits: BTreeMap<RackId, u32>,
    /// Like `rack_multicast_groups_limits`, for hosts without a rack, keyed by their
    /// GPU chassis serial.
    pub chassis_serial_multicast_groups_limits: BTreeMap<String, u32>,

    pub config_version: ConfigVersion,

    pub partition_state: LogicalPartitionState,

    pub created: DateTime<Utc>,
    pub updated: DateTime<Utc>,
    pub deleted: Option<DateTime<Utc>>,
}

/// Where an admin-set multicast groups limit applies: a logical partition's
/// physical partitions on one rack, or, for hosts without a rack, on one GPU
/// chassis. A host is in the scope of its rack if it has one, else its chassis.
#[derive(Debug, Clone, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub enum MulticastGroupsLimitScope {
    Rack(RackId),
    ChassisSerial(String),
}

impl LogicalPartition {
    /// The admin-set multicast groups limit for this logical partition in `scope`,
    /// or `None` for the default.
    pub fn multicast_groups_limit(&self, scope: &MulticastGroupsLimitScope) -> Option<u32> {
        match scope {
            MulticastGroupsLimitScope::Rack(rack_id) => {
                self.rack_multicast_groups_limits.get(rack_id)
            }
            MulticastGroupsLimitScope::ChassisSerial(serial) => {
                self.chassis_serial_multicast_groups_limits.get(serial)
            }
        }
        .copied()
    }
}

/// Returns whether a logical partition was deleted by user
pub fn is_marked_as_deleted(partition: &LogicalPartition) -> bool {
    partition.deleted.is_some()
}

#[derive(Debug, Serialize, Deserialize)]
pub struct LogicalPartitionSnapshotPgJson {
    pub id: NvLinkLogicalPartitionId,
    pub name: String,
    pub description: String,
    pub labels: HashMap<String, String>,
    pub tenant_organization_id: TenantOrganizationId,
    pub rack_multicast_groups_limits: BTreeMap<RackId, u32>,
    pub chassis_serial_multicast_groups_limits: BTreeMap<String, u32>,
    // The row's `scale_multicast_with_gpu_count` column (#9925, never in a release) is
    // deliberately not read: GPU-count scaling was replaced by the overrides above, and
    // a row that saved `true` gets the default unless an override applies. A later
    // migration drops the column.
    pub config_version: ConfigVersion,
    pub partition_state: LogicalPartitionState,
    pub created: DateTime<Utc>,
    pub updated: DateTime<Utc>,
    pub deleted: Option<DateTime<Utc>>,
}

impl TryFrom<LogicalPartitionSnapshotPgJson> for LogicalPartition {
    type Error = sqlx::Error;
    fn try_from(value: LogicalPartitionSnapshotPgJson) -> sqlx::Result<Self> {
        Ok(Self {
            id: value.id,
            name: value.name,
            description: value.description,
            labels: value.labels,
            tenant_organization_id: value.tenant_organization_id,
            rack_multicast_groups_limits: value.rack_multicast_groups_limits,
            chassis_serial_multicast_groups_limits: value.chassis_serial_multicast_groups_limits,
            config_version: value.config_version,
            partition_state: value.partition_state,
            created: value.created,
            updated: value.updated,
            deleted: value.deleted,
        })
    }
}

impl<'r> FromRow<'r, PgRow> for LogicalPartitionSnapshotPgJson {
    fn from_row(row: &'r PgRow) -> Result<Self, sqlx::Error> {
        // Json<T> deserializes the row bytes straight into the snapshot
        // struct, skipping the intermediate serde_json::Value DOM.
        let json: sqlx::types::Json<LogicalPartitionSnapshotPgJson> = row.try_get(0)?;
        Ok(json.0)
    }
}
