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
use config_version::ConfigVersion;
use model::attestation::profile::{
    ANY_HARDWARE_CLASS, AttestationPolicyDocument, AttestationProfile, ProfileResolution,
};
use sqlx::PgConnection;

use crate::db_read::{AsDbReader, DbReader};
use crate::{DatabaseError, DatabaseResult, Transaction};

const KIND: &str = "attestation profile";

/// Stores the first profile for a class, at the initial version.
///
/// The document is validated before the insert, and a class that already has
/// a profile is an `AlreadyFoundError` rather than an overwrite; [`update`]
/// is the way to replace one.
pub async fn create(
    txn: &mut PgConnection,
    hardware_class: &str,
    policy_document: &AttestationPolicyDocument,
    updated_by: &str,
) -> DatabaseResult<AttestationProfile> {
    policy_document.validate()?;

    let query = r#"
        INSERT INTO attestation_profiles (hardware_class, version, policy_document, updated_by)
        VALUES ($1, $2, $3::jsonb, $4)
        RETURNING hardware_class, version, policy_document, updated_at, updated_by
    "#;
    sqlx::query_as(query)
        .bind(hardware_class)
        .bind(ConfigVersion::initial())
        .bind(sqlx::types::Json(policy_document))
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

/// Reads the profile stored against exactly this class, with no fallback to
/// `any`. [`resolve`] applies the fallback an endpoint would actually get.
pub async fn find(
    db: impl DbReader<'_>,
    hardware_class: &str,
) -> DatabaseResult<Option<AttestationProfile>> {
    let query = "SELECT hardware_class, version, policy_document, updated_at, updated_by
                 FROM attestation_profiles WHERE hardware_class = $1";
    sqlx::query_as(query)
        .bind(hardware_class)
        .fetch_optional(db)
        .await
        .map_err(|error| DatabaseError::query(query, error))
}

/// Reads and locks the matching profile so the caller can compare versions and
/// write in the same transaction. Returns `None` if no profile matches.
///
/// A project transaction is required; a bare connection is rejected:
///
/// ```compile_fail
/// async fn lock_profile(connection: &mut sqlx::PgConnection) {
///     db::attestation_profile::find_for_update(connection, "any")
///         .await
///         .unwrap();
/// }
/// ```
pub async fn find_for_update(
    txn: &mut Transaction<'_>,
    hardware_class: &str,
) -> DatabaseResult<Option<AttestationProfile>> {
    let query = "SELECT hardware_class, version, policy_document, updated_at, updated_by
                 FROM attestation_profiles WHERE hardware_class = $1 FOR UPDATE";
    sqlx::query_as(query)
        .bind(hardware_class)
        .fetch_optional(txn)
        .await
        .map_err(|error| DatabaseError::query(query, error))
}

/// Finds the profile that applies to the class recorded on an endpoint.
///
/// `recorded_class` is what `explored_endpoints.hardware_class` holds: a
/// derived class name, or nothing at all when no exploration has recorded one.
/// An exact class match wins over `any`, and an endpoint with no class reaches
/// `any` too, since a profile written for everything is one an operator meant
/// to apply to hardware they had not classified either.
///
/// Each attempted lookup borrows the supplied [`AsDbReader`]; this helper
/// starts no transaction. A shared snapshot depends on the caller's handle
/// and isolation level.
pub async fn resolve<DB: AsDbReader>(
    db: &mut DB,
    recorded_class: Option<&str>,
) -> DatabaseResult<ProfileResolution> {
    if let Some(recorded_class) = recorded_class
        && let Some(profile) = find(db.as_db_reader(), recorded_class).await?
    {
        return Ok(ProfileResolution::Resolved {
            profile,
            used_any_fallback: false,
        });
    }

    match find(db.as_db_reader(), ANY_HARDWARE_CLASS).await? {
        Some(profile) => Ok(ProfileResolution::Resolved {
            profile,
            used_any_fallback: true,
        }),
        None if recorded_class.is_none() => Ok(ProfileResolution::ClassNotRecorded),
        None => Ok(ProfileResolution::NoProfile),
    }
}

/// Every profile, ordered by class so pages and diffs stay stable.
pub async fn list(db: impl DbReader<'_>) -> DatabaseResult<Vec<AttestationProfile>> {
    let query = "SELECT hardware_class, version, policy_document, updated_at, updated_by
                 FROM attestation_profiles ORDER BY hardware_class";
    sqlx::query_as(query)
        .fetch_all(db)
        .await
        .map_err(|error| DatabaseError::query(query, error))
}

/// Replaces the policy, failing if another writer has moved the row on since
/// `expected_version` was read.
pub async fn update(
    txn: &mut PgConnection,
    hardware_class: &str,
    policy_document: &AttestationPolicyDocument,
    updated_by: &str,
    expected_version: ConfigVersion,
) -> DatabaseResult<AttestationProfile> {
    policy_document.validate()?;

    let query = r#"
        UPDATE attestation_profiles
        SET policy_document = $1::jsonb,
            version = $2,
            updated_by = $3,
            updated_at = now()
        WHERE hardware_class = $4
          AND version = $5
        RETURNING hardware_class, version, policy_document, updated_at, updated_by
    "#;
    sqlx::query_as(query)
        .bind(sqlx::types::Json(policy_document))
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

/// Removes the profile, failing if another writer has moved the row on since
/// `expected_version` was read.
pub async fn delete(
    txn: &mut PgConnection,
    hardware_class: &str,
    expected_version: ConfigVersion,
) -> DatabaseResult<()> {
    let query = "DELETE FROM attestation_profiles WHERE hardware_class = $1 AND version = $2";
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

#[cfg(test)]
mod test {
    use chrono::{DateTime, Utc};
    use model::attestation::profile::{AttesterSelection, AttesterSelectionMode, ComponentIdMatch};
    use sqlx::Connection;

    use super::*;
    use crate::TransactionVending as _;

    const OPERATOR: &str = "external-role/nico-admin";

    fn policy(
        mode: AttesterSelectionMode,
        ids: Vec<ComponentIdMatch>,
    ) -> AttestationPolicyDocument {
        AttestationPolicyDocument::new(AttesterSelection {
            mode,
            component_ids: ids,
        })
    }

    fn gpu_allowlist() -> AttestationPolicyDocument {
        policy(
            AttesterSelectionMode::Allowlist,
            vec![ComponentIdMatch::Prefix("HGX_IRoT_GPU_".to_string())],
        )
    }

    #[crate::sqlx_test]
    async fn attestation_profile_queries_survive_added_columns(pool: sqlx::PgPool) {
        let mut api_connection = pool.acquire().await.unwrap();
        let mut txn = crate::Transaction::begin_inner(&mut api_connection)
            .await
            .unwrap();
        exercise_profile_queries(&mut txn).await;
        // Release the row lock and fixture, but keep the connection's cached statements.
        txn.rollback().await.unwrap();
        assert!(api_connection.cached_statements_size() > 0);

        // A migration commits on another connection while the API connection stays open.
        let mut migration = pool.txn_begin().await.unwrap();
        sqlx::raw_sql(
            "SET LOCAL lock_timeout = '5s';
             ALTER TABLE attestation_profiles ADD COLUMN test_added_column text;",
        )
        .execute(&mut *migration)
        .await
        .unwrap();
        migration.commit().await.unwrap();

        let mut txn = crate::Transaction::begin_inner(&mut api_connection)
            .await
            .unwrap();
        let updated = exercise_profile_queries(&mut txn).await;
        txn.commit().await.unwrap();

        let stored = find(&mut *api_connection, &updated.hardware_class)
            .await
            .unwrap()
            .unwrap();
        assert_profile(&stored, &updated);
    }

    async fn exercise_profile_queries(txn: &mut Transaction<'_>) -> AttestationProfile {
        // Both the insert default and update use `now()`, which is fixed for this transaction.
        let transaction_time: DateTime<Utc> = sqlx::query_scalar("SELECT now()")
            .fetch_one(&mut *txn)
            .await
            .unwrap();
        let created = create(txn, "dell-inc_poweredge-r750", &gpu_allowlist(), OPERATOR)
            .await
            .unwrap();
        assert_eq!(
            created.version.version_nr(),
            ConfigVersion::initial().version_nr()
        );
        let expected = AttestationProfile {
            hardware_class: "dell-inc_poweredge-r750".to_string(),
            version: created.version,
            policy_document: gpu_allowlist(),
            updated_at: transaction_time,
            updated_by: OPERATOR.to_string(),
        };
        assert_profile(&created, &expected);

        let found = find(&mut *txn, &expected.hardware_class)
            .await
            .unwrap()
            .unwrap();
        assert_profile(&found, &expected);
        let locked = find_for_update(txn, &expected.hardware_class)
            .await
            .unwrap()
            .unwrap();
        assert_profile(&locked, &expected);
        let listed = list(&mut *txn).await.unwrap();
        assert_eq!(listed.len(), 1);
        assert_profile(&listed[0], &expected);

        let replacement = policy(
            AttesterSelectionMode::Denylist,
            vec![ComponentIdMatch::Exact("BMC_IRoT".to_string())],
        );
        let updated = update(
            txn,
            &expected.hardware_class,
            &replacement,
            "external-role/profile-editor",
            expected.version,
        )
        .await
        .unwrap();
        assert_eq!(
            updated.version.version_nr(),
            expected.version.increment().version_nr()
        );
        let expected_update = AttestationProfile {
            hardware_class: expected.hardware_class,
            version: updated.version,
            policy_document: replacement,
            updated_at: transaction_time,
            updated_by: "external-role/profile-editor".to_string(),
        };
        assert_profile(&updated, &expected_update);
        updated
    }

    fn assert_profile(actual: &AttestationProfile, expected: &AttestationProfile) {
        assert_eq!(actual.hardware_class, expected.hardware_class);
        assert_eq!(actual.version, expected.version);
        assert_eq!(actual.policy_document, expected.policy_document);
        assert_eq!(actual.updated_at, expected.updated_at);
        assert_eq!(actual.updated_by, expected.updated_by);
    }

    #[crate::sqlx_test]
    async fn create_stores_a_policy_that_reads_back_unchanged(pool: sqlx::PgPool) {
        let mut txn = pool.txn_begin().await.unwrap();

        let created = create(
            &mut txn,
            "dell-inc_poweredge-r750",
            &gpu_allowlist(),
            OPERATOR,
        )
        .await
        .unwrap();

        // A ConfigVersion carries a timestamp taken when it was minted, so
        // only the counter is comparable against a freshly built value.
        assert_eq!(
            created.version.version_nr(),
            ConfigVersion::initial().version_nr()
        );
        assert_eq!(created.updated_by, OPERATOR);

        let found = find(&mut *txn, "dell-inc_poweredge-r750")
            .await
            .unwrap()
            .unwrap();
        assert_eq!(found.policy_document, gpu_allowlist());
        assert_eq!(found.version, created.version);
        assert!(
            find(&mut *txn, "nvidia_dgx-gb200").await.unwrap().is_none(),
            "a class with no profile reads as absent, not as a default"
        );
    }

    #[crate::sqlx_test]
    async fn a_class_can_hold_only_one_profile(pool: sqlx::PgPool) {
        let mut txn = pool.txn_begin().await.unwrap();
        create(
            &mut txn,
            "dell-inc_poweredge-r750",
            &gpu_allowlist(),
            OPERATOR,
        )
        .await
        .unwrap();

        let error = create(
            &mut txn,
            "dell-inc_poweredge-r750",
            &gpu_allowlist(),
            OPERATOR,
        )
        .await
        .expect_err("a second create for one class must be refused");

        assert!(
            matches!(error, DatabaseError::AlreadyFoundError { .. }),
            "expected an already-exists error, got {error:?}"
        );
    }

    #[crate::sqlx_test]
    async fn update_moves_the_version_on_and_refuses_a_stale_one(pool: sqlx::PgPool) {
        let mut txn = pool.txn_begin().await.unwrap();
        let created = create(
            &mut txn,
            "dell-inc_poweredge-r750",
            &gpu_allowlist(),
            OPERATOR,
        )
        .await
        .unwrap();

        let replacement = policy(AttesterSelectionMode::All, vec![]);
        let updated = update(
            &mut txn,
            "dell-inc_poweredge-r750",
            &replacement,
            OPERATOR,
            created.version,
        )
        .await
        .unwrap();

        assert_eq!(
            updated.version.version_nr(),
            created.version.increment().version_nr()
        );
        assert_ne!(updated.version, created.version);
        assert_eq!(updated.policy_document, replacement);

        // The version the caller read is now stale, so a second write against
        // it must not silently overwrite the first.
        let error = update(
            &mut txn,
            "dell-inc_poweredge-r750",
            &gpu_allowlist(),
            OPERATOR,
            created.version,
        )
        .await
        .expect_err("a stale version must be refused");

        assert!(
            matches!(error, DatabaseError::ConcurrentModificationError(..)),
            "expected a concurrent-modification error, got {error:?}"
        );
        let stored = find(&mut *txn, "dell-inc_poweredge-r750")
            .await
            .unwrap()
            .unwrap();
        assert_eq!(
            stored.policy_document, replacement,
            "the refused write must leave the stored policy alone"
        );
    }

    #[crate::sqlx_test]
    async fn delete_refuses_a_stale_version_and_a_later_create_cannot_be_mistaken_for_the_old_row(
        pool: sqlx::PgPool,
    ) {
        let mut txn = pool.txn_begin().await.unwrap();
        let created = create(
            &mut txn,
            "dell-inc_poweredge-r750",
            &gpu_allowlist(),
            OPERATOR,
        )
        .await
        .unwrap();
        let updated = update(
            &mut txn,
            "dell-inc_poweredge-r750",
            &policy(AttesterSelectionMode::All, vec![]),
            OPERATOR,
            created.version,
        )
        .await
        .unwrap();

        let error = delete(&mut txn, "dell-inc_poweredge-r750", created.version)
            .await
            .expect_err("a stale version must be refused");
        assert!(
            matches!(error, DatabaseError::ConcurrentModificationError(..)),
            "expected a concurrent-modification error, got {error:?}"
        );
        assert!(
            find(&mut *txn, "dell-inc_poweredge-r750")
                .await
                .unwrap()
                .is_some(),
            "the refused delete must leave the row in place"
        );

        delete(&mut txn, "dell-inc_poweredge-r750", updated.version)
            .await
            .unwrap();
        assert!(
            find(&mut *txn, "dell-inc_poweredge-r750")
                .await
                .unwrap()
                .is_none()
        );

        // The counter restarts, but the token carries a timestamp, so the
        // version a caller read before the delete cannot match the new row.
        let recreated = create(
            &mut txn,
            "dell-inc_poweredge-r750",
            &gpu_allowlist(),
            OPERATOR,
        )
        .await
        .unwrap();
        assert_eq!(recreated.version.version_nr(), created.version.version_nr());
        assert_ne!(recreated.version, created.version);
    }

    /// A resolution reduced to what a caller acts on, so a case table can
    /// state its expectation as one readable value.
    fn summarize(resolved: ProfileResolution) -> String {
        match resolved {
            ProfileResolution::Resolved {
                profile,
                used_any_fallback: false,
            } => format!("the {} profile", profile.hardware_class),
            ProfileResolution::Resolved {
                profile,
                used_any_fallback: true,
            } => format!("the {} profile, as a fallback", profile.hardware_class),
            ProfileResolution::ClassNotRecorded => "no class recorded".to_string(),
            ProfileResolution::NoProfile => "no profile".to_string(),
        }
    }

    /// The fallback order in one place: a class's own profile outranks `any`,
    /// an endpoint with no class recorded still reaches `any`, and the two ways
    /// of finding nothing stay distinct, because an operator fixes a missing
    /// profile and an unexplored endpoint differently.
    #[crate::sqlx_test]
    async fn resolution_prefers_the_class_over_any(pool: sqlx::PgPool) {
        struct Case {
            scenario: &'static str,
            stored: &'static [&'static str],
            recorded: Option<&'static str>,
            expect: &'static str,
        }

        let cases = [
            Case {
                scenario: "the class has its own profile",
                stored: &["dell-inc_poweredge-r750", ANY_HARDWARE_CLASS],
                recorded: Some("dell-inc_poweredge-r750"),
                expect: "the dell-inc_poweredge-r750 profile",
            },
            Case {
                scenario: "a class with no profile of its own falls back",
                stored: &[ANY_HARDWARE_CLASS],
                recorded: Some("dell-inc_poweredge-r750"),
                expect: "the any profile, as a fallback",
            },
            Case {
                scenario: "a class with neither its own profile nor a fallback finds nothing",
                stored: &[],
                recorded: Some("dell-inc_poweredge-r750"),
                expect: "no profile",
            },
            Case {
                scenario: "an endpoint with no class recorded falls back",
                stored: &[ANY_HARDWARE_CLASS],
                recorded: None,
                expect: "the any profile, as a fallback",
            },
            Case {
                scenario: "no class and no fallback is its own answer",
                stored: &["dell-inc_poweredge-r750"],
                recorded: None,
                expect: "no class recorded",
            },
        ];

        for case in cases {
            let mut txn = pool.txn_begin().await.unwrap();
            for class in case.stored {
                create(&mut txn, class, &gpu_allowlist(), OPERATOR)
                    .await
                    .unwrap();
            }

            let resolved = resolve(txn.as_mut(), case.recorded).await.unwrap();

            assert_eq!(summarize(resolved), case.expect, "{}", case.scenario);
            txn.rollback().await.unwrap();
        }
    }

    #[crate::sqlx_test]
    async fn list_orders_by_class(pool: sqlx::PgPool) {
        let mut txn = pool.txn_begin().await.unwrap();
        let all = policy(AttesterSelectionMode::All, vec![]);
        for class in ["dell-inc_poweredge-r750", "any", "nvidia_dgx-gb200"] {
            create(&mut txn, class, &all, OPERATOR).await.unwrap();
        }

        let classes: Vec<_> = list(&mut *txn)
            .await
            .unwrap()
            .into_iter()
            .map(|profile| profile.hardware_class)
            .collect();

        assert_eq!(
            classes,
            [
                ANY_HARDWARE_CLASS,
                "dell-inc_poweredge-r750",
                "nvidia_dgx-gb200"
            ]
        );
    }
}
