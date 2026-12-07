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

use carbide_uuid::DbTable;
use carbide_uuid::device::DeviceId;
use carbide_uuid::firmware_baseline::FirmwareBaselineId;
use carbide_uuid::rack::{RackId, RackProfileId};
use chrono::{DateTime, Utc};
use model::firmware_baseline::FirmwareBaselineScope;
use model::rack_type::RackCapabilityType;
use sqlx::postgres::PgRow;
use sqlx::{PgConnection, Row};

use crate::db_read::DbReader;
use crate::{DatabaseError, DatabaseResult};

/// A stored firmware baseline.
#[derive(Clone, Debug, sqlx::FromRow, carbide_macros::DbTable)]
#[db_table(name = "firmware_baselines")]
pub struct FirmwareBaselineRow {
    /// The baseline's ID, `{product}_{milestone}`.
    pub id: FirmwareBaselineId,
    /// The hash of the manifest's firmware content.
    pub content_sha256: String,
    /// The manifest's product name.
    pub product: String,
    /// The name of the manifest's milestone.
    pub milestone: String,
    /// The manifest as submitted.
    pub manifest: String,
    /// When the baseline was stored.
    pub created_at: DateTime<Utc>,
}

/// A firmware baseline to store.
#[derive(Clone, Copy, Debug)]
pub struct NewFirmwareBaseline<'a> {
    /// The hash of the manifest's firmware content.
    pub content_sha256: &'a str,
    /// The manifest's product name.
    pub product: &'a str,
    /// The name of the manifest's milestone.
    pub milestone: &'a str,
    /// The manifest as submitted.
    pub manifest: &'a str,
}

/// The baseline that devices of one type in one scope should run.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct FirmwareBaselineAssignment {
    /// The devices the assignment covers.
    pub scope: FirmwareBaselineScope,
    /// The type of device in the scope the assignment covers.
    pub device_type: RackCapabilityType,
    /// The ID of the assigned baseline.
    pub baseline_id: FirmwareBaselineId,
    /// When the scope and device type were first assigned a baseline.
    pub created_at: DateTime<Utc>,
    /// When the assignment was last written.
    pub updated_at: DateTime<Utc>,
}

const ASSIGNMENT_COLUMNS: &str = "rack_profile_id, vendor, model, rack_id, device_id, \
    device_type, baseline_id, created_at, updated_at";

impl<'r> sqlx::FromRow<'r, PgRow> for FirmwareBaselineAssignment {
    fn from_row(row: &'r PgRow) -> Result<Self, sqlx::Error> {
        let scope = match (
            row.try_get::<Option<RackProfileId>, _>("rack_profile_id")?,
            row.try_get::<Option<String>, _>("vendor")?,
            row.try_get::<Option<String>, _>("model")?,
            row.try_get::<Option<RackId>, _>("rack_id")?,
            row.try_get::<Option<DeviceId>, _>("device_id")?,
        ) {
            (Some(id), None, None, None, None) => FirmwareBaselineScope::RackProfile(id),
            (None, Some(vendor), Some(model), None, None) => {
                FirmwareBaselineScope::VendorModel { vendor, model }
            }
            (None, None, None, Some(id), None) => FirmwareBaselineScope::Rack(id),
            (None, None, None, None, Some(id)) => FirmwareBaselineScope::Device(id),
            _ => {
                return Err(sqlx::Error::Decode(
                    "firmware baseline assignment has no single scope".into(),
                ));
            }
        };
        Ok(Self {
            scope,
            device_type: row.try_get("device_type")?,
            baseline_id: row.try_get("baseline_id")?,
            created_at: row.try_get("created_at")?,
            updated_at: row.try_get("updated_at")?,
        })
    }
}

#[derive(Clone, Copy)]
struct ScopeColumns<'a> {
    rack_profile_id: Option<&'a RackProfileId>,
    vendor: Option<&'a str>,
    model: Option<&'a str>,
    rack_id: Option<&'a RackId>,
    device_id: Option<&'a DeviceId>,
    key: &'static str,
    condition: &'static str,
}

impl<'a> From<&'a FirmwareBaselineScope> for ScopeColumns<'a> {
    fn from(scope: &'a FirmwareBaselineScope) -> Self {
        let none = Self {
            rack_profile_id: None,
            vendor: None,
            model: None,
            rack_id: None,
            device_id: None,
            key: "",
            condition: "",
        };
        match scope {
            FirmwareBaselineScope::RackProfile(id) => Self {
                rack_profile_id: Some(id),
                key: "rack_profile_id",
                condition: "rack_profile_id = $1",
                ..none
            },
            FirmwareBaselineScope::VendorModel { vendor, model } => Self {
                vendor: Some(vendor),
                model: Some(model),
                key: "vendor, lower(model)",
                condition: "vendor = $2 AND lower(model) = lower($3)",
                ..none
            },
            FirmwareBaselineScope::Rack(id) => Self {
                rack_id: Some(id),
                key: "rack_id",
                condition: "rack_id = $4",
                ..none
            },
            FirmwareBaselineScope::Device(id) => Self {
                device_id: Some(id),
                key: "device_id",
                condition: "device_id = $5",
                ..none
            },
        }
    }
}

/// Stores `baseline`, or returns the stored baseline with the same ID and
/// content hash. Fails if the stored baseline with that ID has other content.
pub async fn insert(
    txn: &mut PgConnection,
    baseline: NewFirmwareBaseline<'_>,
) -> DatabaseResult<FirmwareBaselineRow> {
    let id = FirmwareBaselineId::new(baseline.product, baseline.milestone);
    let query = format!(
        r#"
        INSERT INTO firmware_baselines (id, content_sha256, product, milestone, manifest)
        VALUES ($1, $2, $3, $4, $5)
        ON CONFLICT (id)
        DO UPDATE SET id = EXCLUDED.id
        WHERE firmware_baselines.content_sha256 = EXCLUDED.content_sha256
        RETURNING {}
    "#,
        FirmwareBaselineRow::db_table_columns()
    );

    sqlx::query_as(sqlx::AssertSqlSafe(query.as_str()))
        .bind(&id)
        .bind(baseline.content_sha256)
        .bind(baseline.product)
        .bind(baseline.milestone)
        .bind(baseline.manifest)
        .fetch_optional(txn)
        .await
        .map_err(|e| DatabaseError::query(&query, e))?
        .ok_or_else(|| DatabaseError::AlreadyFoundError {
            kind: "firmware baseline",
            id: id.as_str().to_owned(),
        })
}

/// The stored baseline with `id`.
pub async fn get(
    conn: impl DbReader<'_>,
    id: &FirmwareBaselineId,
) -> DatabaseResult<Option<FirmwareBaselineRow>> {
    let query = format!(
        "SELECT {} FROM firmware_baselines WHERE id = $1",
        FirmwareBaselineRow::db_table_columns()
    );

    sqlx::query_as(sqlx::AssertSqlSafe(query.as_str()))
        .bind(id)
        .fetch_optional(conn)
        .await
        .map_err(|e| DatabaseError::query(&query, e))
}

/// Assigns the baseline `baseline_id` to devices of `device_type` in
/// `scope`, replacing the previous assignment for that scope and device type.
pub async fn assign(
    txn: &mut PgConnection,
    scope: &FirmwareBaselineScope,
    device_type: &RackCapabilityType,
    baseline_id: &FirmwareBaselineId,
) -> DatabaseResult<FirmwareBaselineAssignment> {
    let columns = ScopeColumns::from(scope);
    let query = format!(
        r#"
        INSERT INTO firmware_baseline_assignments
            (rack_profile_id, vendor, model, rack_id, device_id, device_type, baseline_id)
        VALUES ($1, $2, $3, $4, $5, $6, $7)
        ON CONFLICT ({}, device_type)
        DO UPDATE SET
            model = EXCLUDED.model,
            baseline_id = EXCLUDED.baseline_id,
            updated_at = clock_timestamp()
        RETURNING {ASSIGNMENT_COLUMNS}
    "#,
        columns.key
    );

    sqlx::query_as(sqlx::AssertSqlSafe(query.as_str()))
        .bind(columns.rack_profile_id)
        .bind(columns.vendor)
        .bind(columns.model)
        .bind(columns.rack_id)
        .bind(columns.device_id)
        .bind(device_type)
        .bind(baseline_id)
        .fetch_one(txn)
        .await
        .map_err(|e| DatabaseError::query(&query, e))
}

/// The assignments in `scope`, ordered by device type.
pub async fn assignments(
    conn: impl DbReader<'_>,
    scope: &FirmwareBaselineScope,
) -> DatabaseResult<Vec<FirmwareBaselineAssignment>> {
    let columns = ScopeColumns::from(scope);
    let query = format!(
        r#"
        SELECT {ASSIGNMENT_COLUMNS}
        FROM firmware_baseline_assignments
        WHERE {}
        ORDER BY device_type
    "#,
        columns.condition
    );

    sqlx::query_as(sqlx::AssertSqlSafe(query.as_str()))
        .bind(columns.rack_profile_id)
        .bind(columns.vendor)
        .bind(columns.model)
        .bind(columns.rack_id)
        .bind(columns.device_id)
        .fetch_all(conn)
        .await
        .map_err(|e| DatabaseError::query(&query, e))
}

#[cfg(test)]
mod tests {
    use std::str::FromStr;

    use carbide_uuid::device::DeviceId;
    use carbide_uuid::rack::{RackId, RackProfileId};
    use carbide_uuid::switch::SwitchId;
    use model::firmware_baseline::FirmwareBaselineScope;
    use model::rack_type::RackCapabilityType;

    use super::NewFirmwareBaseline;
    use crate::TransactionVending as _;

    fn baseline<'a>(
        milestone: &'a str,
        content_sha256: &'a str,
        manifest: &'a str,
    ) -> NewFirmwareBaseline<'a> {
        NewFirmwareBaseline {
            content_sha256,
            product: "DGXGB200",
            milestone,
            manifest,
        }
    }

    #[crate::sqlx_test]
    async fn insert_keeps_one_baseline_per_id(
        pool: sqlx::PgPool,
    ) -> Result<(), Box<dyn std::error::Error>> {
        let mut txn = pool.txn_begin().await?;
        let first = r#"{"Tags":["first"]}"#;
        let second = r#"{"Tags":["second"]}"#;

        let stored = super::insert(&mut txn, baseline("DGX-2.0.00-build52", "a", first)).await?;
        let again = super::insert(&mut txn, baseline("DGX-2.0.00-build52", "a", second)).await?;
        let fetched = super::get(&mut txn, &stored.id)
            .await?
            .map(|row| row.manifest);
        let changed = super::insert(&mut txn, baseline("DGX-2.0.00-build52", "b", first)).await;

        assert_eq!(stored.id.as_str(), "DGXGB200_DGX-2.0.00-build52");
        assert_eq!(again.id, stored.id);
        assert_eq!(again.manifest, first);
        assert_eq!(fetched.as_deref(), Some(first));
        assert_eq!(
            changed.unwrap_err().to_string(),
            "firmware baseline already exists: DGXGB200_DGX-2.0.00-build52"
        );
        Ok(())
    }

    #[crate::sqlx_test]
    async fn assign_replaces_the_same_scope_and_device_type(
        pool: sqlx::PgPool,
    ) -> Result<(), Box<dyn std::error::Error>> {
        let mut txn = pool.txn_begin().await?;
        let old = super::insert(&mut txn, baseline("DGX-2.0.00-build52", "a", "{}"))
            .await?
            .id;
        let new = super::insert(&mut txn, baseline("DGX-2.0.00-build53", "b", "{}"))
            .await?
            .id;
        let profile =
            FirmwareBaselineScope::RackProfile(RackProfileId::new("GB200_NVL72R1_C2G4_NVIDIA"));
        let vendor_model = |model: &str| FirmwareBaselineScope::VendorModel {
            vendor: "Nvidia".to_string(),
            model: model.to_string(),
        };
        let rack = FirmwareBaselineScope::Rack(RackId::new("rack-1"));
        let device = FirmwareBaselineScope::Device(DeviceId::Switch(SwitchId::from_str(
            "sw100nsner0op5osl6n85t7772j010jmhafm934n7oej4mlome3okrn9b60",
        )?));

        let cases = [
            (profile.clone(), profile, RackCapabilityType::Compute),
            (
                vendor_model("GB200 NVL"),
                vendor_model("gb200 nvl"),
                RackCapabilityType::Compute,
            ),
            (rack.clone(), rack, RackCapabilityType::Compute),
            (device.clone(), device, RackCapabilityType::Switch),
        ];
        for (scope, replacing, device_type) in cases {
            super::assign(&mut txn, &scope, &device_type, &old).await?;
            super::assign(&mut txn, &replacing, &device_type, &new).await?;

            let stored: Vec<_> = super::assignments(&mut txn, &scope)
                .await?
                .into_iter()
                .map(|assignment| {
                    (
                        assignment.scope,
                        assignment.device_type,
                        assignment.baseline_id,
                    )
                })
                .collect();
            assert_eq!(stored, [(replacing, device_type, new.clone())]);
        }
        Ok(())
    }

    #[crate::sqlx_test]
    async fn assign_keeps_other_device_types_in_the_scope(
        pool: sqlx::PgPool,
    ) -> Result<(), Box<dyn std::error::Error>> {
        let mut txn = pool.txn_begin().await?;
        let old = super::insert(&mut txn, baseline("DGX-2.0.00-build52", "a", "{}"))
            .await?
            .id;
        let new = super::insert(&mut txn, baseline("DGX-2.0.00-build53", "b", "{}"))
            .await?
            .id;
        let scope =
            FirmwareBaselineScope::RackProfile(RackProfileId::new("GB200_NVL72R1_C2G4_NVIDIA"));

        super::assign(&mut txn, &scope, &RackCapabilityType::Compute, &old).await?;
        super::assign(&mut txn, &scope, &RackCapabilityType::Switch, &old).await?;
        super::assign(&mut txn, &scope, &RackCapabilityType::Compute, &new).await?;

        let stored: Vec<_> = super::assignments(&mut txn, &scope)
            .await?
            .into_iter()
            .map(|assignment| (assignment.device_type, assignment.baseline_id))
            .collect();
        assert_eq!(
            stored,
            [
                (RackCapabilityType::Compute, new),
                (RackCapabilityType::Switch, old),
            ]
        );
        Ok(())
    }
}
