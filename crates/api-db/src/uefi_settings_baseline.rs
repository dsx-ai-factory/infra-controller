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
use std::net::IpAddr;

use carbide_uuid::machine::MachineId;
use config_version::ConfigVersion;
use model::site_explorer::is_unidentified_hardware_class;
use model::uefi_settings::{UefiSettingsBaseline, UefiSettingsDocument};
use sqlx::PgConnection;

use crate::db_read::DbReader;
use crate::{DatabaseError, DatabaseResult};

const KIND: &str = "UEFI settings baseline";

/// Stores a new baseline for `hardware_class` at the initial version.
pub async fn create(
    txn: &mut PgConnection,
    hardware_class: &str,
    settings: &UefiSettingsDocument,
    updated_by: &str,
) -> DatabaseResult<UefiSettingsBaseline> {
    settings.validate()?;

    let query = r#"
        INSERT INTO uefi_settings_baselines (hardware_class, version, settings, updated_by)
        VALUES ($1, $2, $3::jsonb, $4)
        RETURNING hardware_class, version, settings, updated_at, updated_by
    "#;
    sqlx::query_as(query)
        .bind(hardware_class)
        .bind(ConfigVersion::initial())
        .bind(sqlx::types::Json(settings))
        .bind(updated_by)
        .fetch_one(txn)
        .await
        .map_err(|error| match error {
            sqlx::Error::Database(db_error) if db_error.is_unique_violation() => {
                DatabaseError::AlreadyFoundError {
                    kind: KIND,
                    id: hardware_class.to_string(),
                }
            }
            error => DatabaseError::query(query, error),
        })
}

/// The baseline for `hardware_class`, if any.
pub async fn find(
    db: impl DbReader<'_>,
    hardware_class: &str,
) -> DatabaseResult<Option<UefiSettingsBaseline>> {
    let query = "SELECT hardware_class, version, settings, updated_at, updated_by
                 FROM uefi_settings_baselines WHERE hardware_class = $1";
    sqlx::query_as(query)
        .bind(hardware_class)
        .fetch_optional(db)
        .await
        .map_err(|error| DatabaseError::query(query, error))
}

/// The baseline for `hardware_class`, if any, locked for the transaction.
pub async fn find_for_update(
    txn: &mut PgConnection,
    hardware_class: &str,
) -> DatabaseResult<Option<UefiSettingsBaseline>> {
    let query = "SELECT hardware_class, version, settings, updated_at, updated_by
                 FROM uefi_settings_baselines WHERE hardware_class = $1 FOR UPDATE";
    sqlx::query_as(query)
        .bind(hardware_class)
        .fetch_optional(txn)
        .await
        .map_err(|error| DatabaseError::query(query, error))
}

/// Every baseline, by hardware class.
pub async fn list(db: impl DbReader<'_>) -> DatabaseResult<Vec<UefiSettingsBaseline>> {
    let query = "SELECT hardware_class, version, settings, updated_at, updated_by
                 FROM uefi_settings_baselines ORDER BY hardware_class";
    sqlx::query_as(query)
        .fetch_all(db)
        .await
        .map_err(|error| DatabaseError::query(query, error))
}

/// Replaces the settings of the baseline at `expected_version`.
pub async fn update(
    txn: &mut PgConnection,
    hardware_class: &str,
    settings: &UefiSettingsDocument,
    updated_by: &str,
    expected_version: ConfigVersion,
) -> DatabaseResult<UefiSettingsBaseline> {
    settings.validate()?;

    let query = r#"
        UPDATE uefi_settings_baselines
        SET settings = $1::jsonb,
            version = $2,
            updated_by = $3,
            updated_at = now()
        WHERE hardware_class = $4
          AND version = $5
        RETURNING hardware_class, version, settings, updated_at, updated_by
    "#;
    sqlx::query_as(query)
        .bind(sqlx::types::Json(settings))
        .bind(expected_version.increment())
        .bind(updated_by)
        .bind(hardware_class)
        .bind(expected_version)
        .fetch_one(txn)
        .await
        .map_err(|error| match error {
            sqlx::Error::RowNotFound => {
                DatabaseError::ConcurrentModificationError(KIND, expected_version.to_string())
            }
            error => DatabaseError::query(query, error),
        })
}

/// Deletes the baseline at `expected_version`.
pub async fn delete(
    txn: &mut PgConnection,
    hardware_class: &str,
    expected_version: ConfigVersion,
) -> DatabaseResult<()> {
    let query = "DELETE FROM uefi_settings_baselines WHERE hardware_class = $1 AND version = $2";
    let deleted = sqlx::query(query)
        .bind(hardware_class)
        .bind(expected_version)
        .execute(txn)
        .await
        .map_err(|error| DatabaseError::query(query, error))?;

    if deleted.rows_affected() == 0 {
        return Err(DatabaseError::ConcurrentModificationError(
            KIND,
            expected_version.to_string(),
        ));
    }
    Ok(())
}

/// Whether any host of `hardware_class` has an instance.
pub async fn hardware_class_has_instances(
    db: impl DbReader<'_>,
    hardware_class: &str,
) -> DatabaseResult<bool> {
    let query = r#"
        SELECT EXISTS (
            SELECT 1
            FROM explored_endpoints e
            JOIN machine_interface_addresses mia ON mia.address = e.address
            JOIN machine_interfaces mi ON mi.id = mia.interface_id
                AND mi.interface_type = 'Bmc'
            JOIN instances i ON i.machine_id = mi.machine_id
            WHERE e.hardware_class = $1
        )
    "#;
    sqlx::query_scalar(query)
        .bind(hardware_class)
        .fetch_one(db)
        .await
        .map_err(|error| DatabaseError::query(query, error))
}

/// The baseline for the hardware class of the BMC at `address`, if any.
pub async fn find_for_bmc_ip(
    db: impl DbReader<'_>,
    address: IpAddr,
) -> DatabaseResult<Option<UefiSettingsBaseline>> {
    let query = "SELECT b.hardware_class, b.version, b.settings, b.updated_at, b.updated_by
                 FROM explored_endpoints e
                 JOIN uefi_settings_baselines b ON b.hardware_class = e.hardware_class
                 WHERE e.address = $1";
    let baseline: Option<UefiSettingsBaseline> = sqlx::query_as(query)
        .bind(address)
        .fetch_optional(db)
        .await
        .map_err(|error| DatabaseError::query(query, error))?;
    Ok(baseline.filter(|baseline| !is_unidentified_hardware_class(&baseline.hardware_class)))
}

/// The machines whose BMC is of `hardware_class`.
pub async fn find_host_machine_ids(
    db: impl DbReader<'_>,
    hardware_class: &str,
) -> DatabaseResult<Vec<MachineId>> {
    let query = r#"
        SELECT mi.machine_id
        FROM explored_endpoints e
        JOIN machine_interface_addresses mia ON mia.address = e.address
        JOIN machine_interfaces mi ON mi.id = mia.interface_id
            AND mi.interface_type = 'Bmc'
            AND mi.machine_id IS NOT NULL
        WHERE e.hardware_class = $1
        ORDER BY mi.machine_id
    "#;
    sqlx::query_scalar(query)
        .bind(hardware_class)
        .fetch_all(db)
        .await
        .map_err(|error| DatabaseError::query(query, error))
}

#[cfg(test)]
mod test {
    use chrono::{DateTime, Utc};
    use serde_json::json;
    use sqlx::Connection;

    use super::*;
    use crate::TransactionVending as _;

    const OPERATOR: &str = "external-role/nico-admin";
    const CLASS: &str = "lenovo_thinksystem-sr675-v3";

    fn settings(attributes: serde_json::Value) -> UefiSettingsDocument {
        UefiSettingsDocument {
            attributes: serde_json::from_value(attributes).unwrap(),
        }
    }

    fn numa() -> UefiSettingsDocument {
        settings(json!({"Memory_NUMANodesPerSocket": "NPS1", "Processors_SMT": true}))
    }

    #[crate::sqlx_test]
    async fn uefi_settings_baseline_queries_survive_added_columns(pool: sqlx::PgPool) {
        let mut api_connection = pool.acquire().await.unwrap();
        let mut txn = crate::Transaction::begin_inner(&mut api_connection)
            .await
            .unwrap();
        exercise_queries(&mut txn).await;
        txn.rollback().await.unwrap();
        assert!(api_connection.cached_statements_size() > 0);

        let mut migration = pool.txn_begin().await.unwrap();
        sqlx::raw_sql(
            "SET LOCAL lock_timeout = '5s';
             ALTER TABLE uefi_settings_baselines ADD COLUMN test_added_column text;",
        )
        .execute(&mut *migration)
        .await
        .unwrap();
        migration.commit().await.unwrap();

        let mut txn = crate::Transaction::begin_inner(&mut api_connection)
            .await
            .unwrap();
        let updated = exercise_queries(&mut txn).await;
        txn.commit().await.unwrap();

        let stored = find(&mut *api_connection, &updated.hardware_class)
            .await
            .unwrap()
            .unwrap();
        assert_baseline(&stored, &updated);
    }

    async fn exercise_queries(txn: &mut PgConnection) -> UefiSettingsBaseline {
        let transaction_time: DateTime<Utc> = sqlx::query_scalar("SELECT now()")
            .fetch_one(&mut *txn)
            .await
            .unwrap();
        let created = create(txn, CLASS, &numa(), OPERATOR).await.unwrap();
        let expected = UefiSettingsBaseline {
            hardware_class: CLASS.to_string(),
            version: created.version,
            settings: numa(),
            updated_at: transaction_time,
            updated_by: OPERATOR.to_string(),
        };
        assert_eq!(
            created.version.version_nr(),
            ConfigVersion::initial().version_nr()
        );
        assert_baseline(&created, &expected);
        assert_baseline(&find(&mut *txn, CLASS).await.unwrap().unwrap(), &expected);
        assert_baseline(
            &find_for_update(txn, CLASS).await.unwrap().unwrap(),
            &expected,
        );
        let listed = list(&mut *txn).await.unwrap();
        assert_eq!(listed.len(), 1);
        assert_baseline(&listed[0], &expected);
        assert!(
            !hardware_class_has_instances(&mut *txn, CLASS)
                .await
                .unwrap()
        );

        let replacement = settings(json!({"Memory_NUMANodesPerSocket": "NPS4"}));
        let updated = update(
            txn,
            CLASS,
            &replacement,
            "external-role/baseline-editor",
            expected.version,
        )
        .await
        .unwrap();
        assert_eq!(
            updated.version.version_nr(),
            expected.version.increment().version_nr()
        );
        assert_baseline(
            &updated,
            &UefiSettingsBaseline {
                hardware_class: CLASS.to_string(),
                version: updated.version,
                settings: replacement,
                updated_at: transaction_time,
                updated_by: "external-role/baseline-editor".to_string(),
            },
        );
        updated
    }

    fn assert_baseline(actual: &UefiSettingsBaseline, expected: &UefiSettingsBaseline) {
        assert_eq!(actual.hardware_class, expected.hardware_class);
        assert_eq!(actual.version, expected.version);
        assert_eq!(actual.settings, expected.settings);
        assert_eq!(actual.updated_at, expected.updated_at);
        assert_eq!(actual.updated_by, expected.updated_by);
    }

    async fn explore(txn: &mut PgConnection, address: &str, hardware_class: &str) {
        let report = model::site_explorer::EndpointExplorationReport {
            hardware_class: Some(hardware_class.to_string()),
            ..Default::default()
        };
        crate::explored_endpoints::insert(address.parse().unwrap(), &report, false, txn)
            .await
            .unwrap();
    }

    #[crate::sqlx_test]
    async fn a_bmc_finds_the_baseline_of_its_recorded_class(pool: sqlx::PgPool) {
        let mut txn = pool.txn_begin().await.unwrap();
        explore(&mut txn, "192.0.2.1", CLASS).await;
        explore(&mut txn, "192.0.2.2", "dell-inc_poweredge-r750").await;
        explore(&mut txn, "192.0.2.3", "unknown_nomodel").await;
        create(&mut txn, CLASS, &numa(), OPERATOR).await.unwrap();
        sqlx::query(
            "INSERT INTO uefi_settings_baselines (hardware_class, version, settings, updated_by)
             VALUES ('unknown_nomodel', $1, $2, 'test')",
        )
        .bind(ConfigVersion::initial())
        .bind(sqlx::types::Json(numa()))
        .execute(&mut *txn)
        .await
        .unwrap();

        let found = find_for_bmc_ip(&mut *txn, "192.0.2.1".parse().unwrap())
            .await
            .unwrap()
            .unwrap();
        assert_eq!(found.hardware_class, CLASS);
        assert_eq!(found.settings, numa());
        for address in ["192.0.2.2", "192.0.2.3", "192.0.2.4"] {
            assert!(
                find_for_bmc_ip(&mut *txn, address.parse().unwrap())
                    .await
                    .unwrap()
                    .is_none(),
                "{address}"
            );
        }
        assert!(
            find_host_machine_ids(&mut *txn, CLASS)
                .await
                .unwrap()
                .is_empty()
        );
    }

    #[crate::sqlx_test]
    async fn a_class_holds_one_baseline(pool: sqlx::PgPool) {
        let mut txn = pool.txn_begin().await.unwrap();
        create(&mut txn, CLASS, &numa(), OPERATOR).await.unwrap();

        let error = create(&mut txn, CLASS, &numa(), OPERATOR)
            .await
            .expect_err("a second baseline for one class is refused");

        assert!(
            matches!(error, DatabaseError::AlreadyFoundError { .. }),
            "{error:?}"
        );
    }

    #[crate::sqlx_test]
    async fn an_invalid_document_is_never_stored(pool: sqlx::PgPool) {
        let mut txn = pool.txn_begin().await.unwrap();

        let error = create(
            &mut txn,
            CLASS,
            &settings(json!({"Fraction": 0.5})),
            OPERATOR,
        )
        .await
        .expect_err("a fractional value is refused");

        assert!(
            matches!(error, DatabaseError::InvalidConfiguration(_)),
            "{error:?}"
        );
        assert!(find(&mut *txn, CLASS).await.unwrap().is_none());
    }

    #[crate::sqlx_test]
    async fn update_refuses_a_stale_version(pool: sqlx::PgPool) {
        let mut txn = pool.txn_begin().await.unwrap();
        let created = create(&mut txn, CLASS, &numa(), OPERATOR).await.unwrap();
        let replacement = settings(json!({"Memory_NUMANodesPerSocket": "NPS2"}));
        update(&mut txn, CLASS, &replacement, OPERATOR, created.version)
            .await
            .unwrap();

        let error = update(&mut txn, CLASS, &numa(), OPERATOR, created.version)
            .await
            .expect_err("a stale version is refused");

        assert!(
            matches!(error, DatabaseError::ConcurrentModificationError(..)),
            "{error:?}"
        );
        assert_eq!(
            find(&mut *txn, CLASS).await.unwrap().unwrap().settings,
            replacement
        );
    }

    #[crate::sqlx_test]
    async fn delete_refuses_a_stale_version_and_removes_the_current_one(pool: sqlx::PgPool) {
        let mut txn = pool.txn_begin().await.unwrap();
        let created = create(&mut txn, CLASS, &numa(), OPERATOR).await.unwrap();
        let updated = update(&mut txn, CLASS, &numa(), OPERATOR, created.version)
            .await
            .unwrap();

        let error = delete(&mut txn, CLASS, created.version)
            .await
            .expect_err("a stale version is refused");
        assert!(
            matches!(error, DatabaseError::ConcurrentModificationError(..)),
            "{error:?}"
        );
        assert!(find(&mut *txn, CLASS).await.unwrap().is_some());

        delete(&mut txn, CLASS, updated.version).await.unwrap();
        assert!(find(&mut *txn, CLASS).await.unwrap().is_none());
    }
}
