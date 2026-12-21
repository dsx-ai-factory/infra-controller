// SPDX-FileCopyrightText: Copyright (c) 2026 NVIDIA CORPORATION & AFFILIATES. All rights reserved.
// SPDX-License-Identifier: Apache-2.0

use model::machine_validation::MachineValidationTestsGetRequest;
use sqlx::PgPool;

use super::migrate_before;
use crate::machine_validation_suites;

const VERSION: i64 = 20261221181831;
const MIGRATION: &str =
    include_str!("../../migrations/20261221181831_machine_validation_vr_platform.sql");
const LEGACY_PLATFORM: &str = "965_XXXXX_XXXX_XXX";
const SCOUT_PLATFORM: &str = "965_xxxxx_xxxx_xxx";

#[crate::sqlx_test]
async fn vr_platform_migration_adds_scout_spelling_without_changing_catalog_policy(
    pool: PgPool,
) -> eyre::Result<()> {
    migrate_before(&pool, VERSION).await;
    // Model a site that has enabled and verified the stock tests for this SKU.
    sqlx::query(
        "UPDATE machine_validation_tests SET is_enabled = true, verified = true
         WHERE $1 = ANY(supported_platforms)",
    )
    .bind(LEGACY_PLATFORM)
    .execute(&pool)
    .await?;

    struct Case {
        id: &'static str,
        version: &'static str,
        before: &'static [&'static str],
        after: &'static [&'static str],
    }
    let cases = [
        Case {
            id: "migration-platform",
            version: "V1-T1",
            before: &["other_platform", LEGACY_PLATFORM],
            after: &["other_platform", LEGACY_PLATFORM, SCOUT_PLATFORM],
        },
        Case {
            id: "migration-platform",
            version: "V2-T2",
            before: &[LEGACY_PLATFORM],
            after: &[LEGACY_PLATFORM, SCOUT_PLATFORM],
        },
        Case {
            id: "migration-both-spellings",
            version: "V1-T1",
            before: &[SCOUT_PLATFORM, "other_platform", LEGACY_PLATFORM],
            after: &[SCOUT_PLATFORM, "other_platform", LEGACY_PLATFORM],
        },
        Case {
            id: "migration-lowercase-only",
            version: "V1-T1",
            before: &[SCOUT_PLATFORM],
            after: &[SCOUT_PLATFORM],
        },
        Case {
            id: "migration-unrelated-platform",
            version: "V1-T1",
            before: &["other_platform"],
            after: &["other_platform"],
        },
        Case {
            id: "migration-no-platforms",
            version: "V1-T1",
            before: &[],
            after: &[],
        },
    ];
    let mut writer = pool.acquire().await?;
    for case in &cases {
        sqlx::query(
            "INSERT INTO machine_validation_tests
                (test_id, version, name, description, command, args, contexts,
                 supported_platforms, is_enabled, verified)
             VALUES ($1, $2, $1, 'platform migration fixture', '/bin/true', '',
                     ARRAY['OnDemand'], $3, false, false)",
        )
        .bind(case.id)
        .bind(case.version)
        .bind(case.before)
        .execute(&mut *writer)
        .await?;
    }
    let metadata_before: serde_json::Value = sqlx::query_scalar(
        "SELECT jsonb_agg(to_jsonb(t) - 'supported_platforms' - 'last_modified_at' ORDER BY test_id, version)
         FROM machine_validation_tests t",
    )
    .fetch_one(&pool)
    .await?;

    let mut expected_selections = Vec::new();
    for context in ["Discovery", "Cleanup"] {
        let request = MachineValidationTestsGetRequest {
            supported_platforms: vec![LEGACY_PLATFORM.to_owned()],
            contexts: vec![context.to_owned()],
            is_enabled: Some(true),
            verified: Some(true),
            ..Default::default()
        };
        let expected = machine_validation_suites::find(&pool, request.clone()).await?;
        assert!(!expected.is_empty(), "stock {context} coverage must exist");
        let missing = machine_validation_suites::find(
            &pool,
            MachineValidationTestsGetRequest {
                supported_platforms: vec![SCOUT_PLATFORM.to_owned()],
                ..request
            },
        )
        .await?;
        assert!(
            missing.is_empty(),
            "reproduce the case-sensitive {context} lookup"
        );
        expected_selections.push((context, expected));
    }

    sqlx::raw_sql(MIGRATION).execute(&pool).await?;

    let metadata_after: serde_json::Value = sqlx::query_scalar(
        "SELECT jsonb_agg(to_jsonb(t) - 'supported_platforms' - 'last_modified_at' ORDER BY test_id, version)
         FROM machine_validation_tests t",
    )
    .fetch_one(&pool)
    .await?;
    assert_eq!(
        metadata_after, metadata_before,
        "test definitions and catalog policy must remain unchanged"
    );
    for case in &cases {
        let platforms: Vec<String> = sqlx::query_scalar(
            "SELECT supported_platforms FROM machine_validation_tests
             WHERE test_id = $1 AND version = $2",
        )
        .bind(case.id)
        .bind(case.version)
        .fetch_one(&pool)
        .await?;
        assert_eq!(platforms, case.after, "{} {}", case.id, case.version);
    }
    // A pre-existing API connection can still update catalog state after migration.
    machine_validation_suites::enable_disable(
        &mut writer,
        "migration-platform".to_owned(),
        "V1-T1".parse()?,
        false,
        false,
        false,
    )
    .await?;
    for (context, expected) in expected_selections {
        for platform in [LEGACY_PLATFORM, SCOUT_PLATFORM] {
            // Reuse a connection opened before migration, as a running API does.
            let selected = machine_validation_suites::find(
                &mut *writer,
                MachineValidationTestsGetRequest {
                    supported_platforms: vec![platform.to_owned()],
                    contexts: vec![context.to_owned()],
                    is_enabled: Some(true),
                    verified: Some(true),
                    ..Default::default()
                },
            )
            .await?;
            let ids = |tests: Vec<model::machine_validation::MachineValidationTest>| {
                tests
                    .into_iter()
                    .map(|test| (test.test_id, test.version))
                    .collect::<Vec<_>>()
            };
            assert_eq!(ids(selected), ids(expected.clone()), "{context} {platform}");
        }
    }
    Ok(())
}
