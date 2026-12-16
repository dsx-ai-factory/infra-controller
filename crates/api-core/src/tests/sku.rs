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
pub(in crate::tests) mod tests {
    use std::time::Duration;

    use carbide_uuid::machine::{HostMachineId, MachineId, StableHostMachineId};
    use db::sku::CURRENT_SKU_VERSION;
    use db::{self, DatabaseError, ObjectFilter, TransactionVending as _, WithTransaction};
    use futures_util::FutureExt;
    use model::expected_machine::{ExpectedMachine, ExpectedMachineData};
    use model::machine::machine_search_config::MachineSearchConfig;
    use model::machine::{
        BomValidating, BomValidatingContext, MachineState, MachineValidatingState,
        MachineValidationContext, ManagedHostState, ValidationState,
    };
    use model::metadata::Metadata;
    use model::sku::{Sku, SkuComponentsReplacement};
    use model::test_support::ManagedHostConfig;
    use sqlx::PgConnection;

    use crate::test_support::fixture_config::{FixtureDefault as _, ManagedHostConfigExt as _};
    use crate::tests::common::api_fixtures::{
        TestEnv, TestEnvOverrides, TestManagedHost, create_managed_host,
        create_managed_host_with_config, create_test_env, create_test_env_with_overrides,
        get_config,
    };
    use crate::tests::common::postgres::{pending_at, wait_for_blocked_query};

    // ================================================================================
    // SKU Test Suite Structure
    // ================================================================================
    //
    // This test suite validates SKU (Stock Keeping Unit) validation behavior across
    // different configuration combinations and machine states.
    //
    // Key configuration parameters (A×B matrix):
    //   A = allow_allocation_on_validation_failure (F=block on failure, T=allow allocation despite failures)
    //   B = auto_generate_missing_sku (F=manual, T=auto-generate)
    //
    // When allow_allocation_on_validation_failure=true, machines with assigned
    // SKUs can proceed to Ready/MachineValidation despite SKU mismatches or
    // missing SKU records.
    //
    // ================================================================================
    //
    // SKU VALIDATION TESTS
    // ================================================================================
    //
    // ┌────┬───┬───┬─────────────────────────────┬────────────────────────────┬──────────────────────────────────────────────────────────┐
    // │ #  │ A │ B │ Scenario                    │ Expected Behavior          │ Test Name                                                │
    // ├────┼───┼───┼─────────────────────────────┼────────────────────────────┼──────────────────────────────────────────────────────────┤
    // │ 1. Machine Creation Scenarios                                                                                                    │
    // ├────┼───┼───┼─────────────────────────────┼────────────────────────────┼──────────────────────────────────────────────────────────┤
    // │1.1 │ F │ * │ Machine created, no SKU     │ Ready (fixture assigns SKU)│ test_machine_creation_succeeds_when_not_assigned         │
    // │1.2 │ F │ * │ Same as 1.1, fixture off    │ Stuck in WaitingForSku     │ test_machine_creation_without_auto_sku                   │
    // ├────┼───┼───┼─────────────────────────────┼────────────────────────────┼──────────────────────────────────────────────────────────┤
    // │ 2. WaitingForSkuAssignment State                                                                                                 │
    // ├────┼───┼───┼─────────────────────────────┼────────────────────────────┼──────────────────────────────────────────────────────────┤
    // │2.1 │ F │ F │ New SKU breaks prior match  │ Unassigned, waits for SKU  │ test_stays_in_waiting_state_when_not_assigned            │
    // │2.2 │ F │ F │ Waiting → Test assigns SKU  │ → UpdatingInventory        │ test_leave_waiting_when_assigned                         │
    // │2.3 │ F │ F │ No SKU assigned             │ Stuck in Waiting           │ test_stuck_in_waiting_without_sku                        │
    // │2.4 │ T │ F │ No SKU assigned             │ Stays in Waiting           │ test_allow_allocation_does_not_bypass_unassigned_sku     │
    // ├────┼───┼───┼─────────────────────────────┼────────────────────────────┼──────────────────────────────────────────────────────────┤
    // │ 3. SkuMissing State                                                                                                              │
    // ├────┼───┼───┼─────────────────────────────┼────────────────────────────┼──────────────────────────────────────────────────────────┤
    // │3.1 │ F │ F │ SKU assigned but missing    │ Stays in SkuMissing        │ test_stays_in_missing_state_when_assigned_sku_is_missing │
    // │3.2 │ F │ F │ SkuMissing → Remove SKU ID  │ → WaitingForSkuAssignment  │ test_proceeds_when_sku_missing                           │
    // │3.3 │ F │ T │ SKU assigned but missing    │ Auto-gen → Ready           │ test_auto_generates_sku_when_missing                     │
    // │3.4 │ T │ F │ SkuMissing state            │ Escapes → MachineValidation│ test_allow_allocation_escapes_from_sku_missing           │
    // ├────┼───┼───┼─────────────────────────────┼────────────────────────────┼──────────────────────────────────────────────────────────┤
    // │ 4. SKU Verification Success Scenarios                                                                                            │
    // ├────┼───┼───┼─────────────────────────────┼────────────────────────────┼──────────────────────────────────────────────────────────┤
    // │4.1 │ F │ * │ SKU assigned and matches    │ MachineValidation → Ready  │ test_discovery_moves_to_machine_validation_state         │
    // │4.2 │ F │ * │ Ready → Manual re-verify    │ Skip MachineVal → Ready    │ test_manual_verify_skips_machine_validation              │
    // │4.3 │ F │ * │ Ready → Manual verify (F→S) │ Skip MachineVal → Ready    │ test_manual_verify_to_failed_to_passed_skips_machine_... │
    // ├────┼───┼───┼─────────────────────────────┼────────────────────────────┼──────────────────────────────────────────────────────────┤
    // │ 5. SKU Verification Failure Scenarios                                                                                            │
    // ├────┼───┼───┼─────────────────────────────┼────────────────────────────┼──────────────────────────────────────────────────────────┤
    // │5.1 │ F │ * │ SKU replaced before verify  │ Replacement mismatch alert │ test_stays_in_failed_when_verification_fails             │
    // │5.2 │ F │ * │ Replace SKU, no re-verify   │ Stays Ready (no validation)│ test_continues_to_ready_when_verification_fails          │
    // │5.3 │ T │ * │ Assigned SKU mismatches     │ → MachineValidation        │ test_allow_allocation_proceeds_despite_sku_mismatch      │
    // ├────┼───┼───┼─────────────────────────────┼────────────────────────────┼──────────────────────────────────────────────────────────┤
    // │ 6. SKU Auto-Matching Scenarios                                                                                                   │
    // ├────┼───┼───┼─────────────────────────────┼────────────────────────────┼──────────────────────────────────────────────────────────┤
    // │6.1 │ F │ * │ Second machine, same HW     │ Auto-match existing → Ready│ test_auto_match_sku                                      │
    // │6.2 │ F │ * │ SKU replacement triggers    │ Re-verify (to BomValidating)│ test_replace_triggers_verify                            │
    // │6.3 │ F │ * │ Unassign + retained status  │ Immediate re-match → Ready │ test_auto_match_after_unassign                           │
    // ├────┼───┼───┼─────────────────────────────┼────────────────────────────┼──────────────────────────────────────────────────────────┤
    // │ 7. SKU Version Compatibility                                                                                                     │
    // ├────┼───┼───┼─────────────────────────────┼────────────────────────────┼──────────────────────────────────────────────────────────┤
    // │7.1 │ F │ * │ Different SKU schema vers   │ Version compatibility test │ test_match_all_sku_versions                              │
    // └────┴───┴───┴─────────────────────────────┴────────────────────────────┴──────────────────────────────────────────────────────────┘
    //
    // Legend:
    //   A = allow_allocation_on_validation_failure (F=false/block, T=true/allow, *=not relevant)
    //   B = auto_generate_missing_sku (F=false/manual, T=true/auto-gen, *=not relevant)
    //
    // ================================================================================

    pub(in crate::tests) const FULL_SKU_DATA: &str = r#"
    {
        "id": "sku id",
        "description": "PowerEdge R760; 2xCPU; 8xGPU; 256 GiB",
        "created": "2025-01-22T04:33:27.950438037Z",
        "updated": "2025-01-22T04:33:27.950438037Z",
        "machines_associated_count": 0,
        "components": {
          "chassis": {
            "vendor": "Dell Inc.",
            "model": "PowerEdge R760",
            "architecture": "x86_64"
          },
          "cpus": [
            {
              "vendor": "GenuineIntel",
              "model": "Intel(R) Xeon(R) Gold 6442Y",
              "thread_count": 48,
              "count": 2
            }
          ],
          "gpus": [
            {
              "vendor": "NVIDIA",
              "model": "NVIDIA L40",
              "count": 8,
              "total_memory": "46068 MiB"
            }
          ],
          "ethernet_devices": [],
          "infiniband_devices": [],
          "memory": [
            {
              "memory_type": "DDR5",
              "capacity_mb": 32768,
              "count": 8
            }
          ],
          "storage": [
            {
              "model": "Dell Ent NVMe CM6 RI 1.92TB",
              "count": 1,
              "min_size_mb": 1800000,
              "max_size_mb": 2000000,
              "pci_patterns": ["/devices/pci0000:00/0000:64:00.0/nvme"]
            }
          ],
          "tpm":
            {
              "vendor": "NPCT75x",
              "model": "",
              "count": 1,
              "version": "2.0"
            }
        },
        "schema_version": 5
    }"#;

    const SKU_DATA: &str = r#"
{
  "id": "sku id",
  "description": "PowerEdge R750; 1xCPU; 1xGPU; 2 GiB; 6xIB",
  "created": "2025-01-24T21:51:12.465131195Z",
  "updated": "2025-01-24T21:51:12.465131195Z",
  "machines_associated_count": 0,
  "components": {
    "chassis": {
      "vendor": "Dell Inc.",
      "model": "PowerEdge R750",
      "architecture": "x86_64"
    },
    "cpus": [
      {
        "vendor": "GenuineIntel",
        "model": "Intel(R) Xeon(R) Gold 6354 CPU @ 3.00GHz",
        "thread_count": 72,
        "count": 1
      }
    ],
    "gpus": [
      {
        "vendor": "NVIDIA",
        "model": "NVIDIA H100 PCIe",
        "total_memory": "81559 MiB",
        "count": 1
      }
    ],
    "ethernet_devices": [],
    "infiniband_devices": [
      {
        "vendor": "0x15b3",
        "model": "MT27800 Family [ConnectX-5]",
        "count": 2,
        "inactive_devices": [0,1]
      },
      {
        "vendor": "0x15b3",
        "model": "MT2910 Family [ConnectX-7]",
        "count": 4,
        "inactive_devices": [0,1,2,3]
      }
    ],
    "storage": [
      {
        "model": "Dell Ent NVMe CM6 RI 1.92TB",
        "count": 1,
        "min_size_mb": 1831420,
        "max_size_mb": 1831420,
        "pci_patterns": ["/devices/pci0000:00/0000:64:00.0/0000:65:00.0/nvme"]
      }
    ],
    "memory": [
      {
        "memory_type": "DDR4",
        "capacity_mb": 1024,
        "count": 2
      }
    ],
    "tpm":
      {
        "vendor": "NPCT75x",
        "model": "",
        "count": 1,
        "version": "2.0"
      }
  },
  "schema_version": 5
}"#;

    pub(in crate::tests) async fn handle_inventory_update(
        pool: &sqlx::PgPool,
        env: &TestEnv,
        mh: &TestManagedHost,
    ) {
        env.run_machine_state_controller_iteration_until_state_condition(
            &mh.host().id,
            3,
            |machine| {
                tracing::info!(
                    machine_state = %machine.current_state(),
                    "waiting for inventory update",
                );
                matches!(
                    machine.current_state(),
                    ManagedHostState::BomValidating {
                        bom_validating_state: BomValidating::UpdatingInventory { .. }
                    }
                )
            },
        )
        .await;

        let mut txn = pool.txn_begin().await.unwrap();
        db::machine::update_discovery_time(&mh.host().id, &mut txn)
            .await
            .unwrap();
        txn.commit().await.unwrap();
    }

    /// Commit a hardware-definition replacement while BOM matching or
    /// verification waits to read it, then let the controller persist its decision.
    ///
    /// # Arguments
    /// * `env` - Controller fixture already in MatchingSku or VerifyingSku.
    /// * `sku` - Replacement hardware definition to commit ahead of the BOM read.
    async fn run_bom_iteration_during_replacement(
        env: &TestEnv,
        sku: &Sku,
    ) -> Result<(), eyre::Error> {
        let mut txn = env.pool.txn_begin().await?;
        db::sku::replace(&mut txn, sku).await?;
        let writer_pid = sqlx::query_scalar("SELECT pg_backend_pid()")
            .fetch_one(txn.as_mut())
            .await?;
        let iteration = env.run_machine_state_controller_iteration_no_requeue();
        tokio::pin!(iteration);
        // The predecessor and current controller both need an ordinary SKU read.
        // The replacement's table lock also protects the initial host snapshot.
        pending_at(iteration.as_mut(), &env.pool, writer_pid, "SELECT").await;
        txn.commit().await?;
        iteration.await;
        Ok(())
    }

    async fn create_test_env_for_bom_validation(
        db_pool: sqlx::PgPool,
        allow_allocation_on_validation_failure: bool,
        find_match_interval: Option<Duration>,
        auto_generate_missing_sku: bool,
    ) -> TestEnv {
        let mut overrides = TestEnvOverrides::default();
        let mut config = get_config();
        config.bom_validation.enabled = true;
        config.bom_validation.allow_allocation_on_validation_failure =
            allow_allocation_on_validation_failure;
        config.bom_validation.ignore_unassigned_machines = false; // Deprecated, will be removed
        config.bom_validation.auto_generate_missing_sku = auto_generate_missing_sku;
        config.bom_validation.auto_generate_missing_sku_interval = Duration::from_secs(2);

        if let Some(find_match_interval) = find_match_interval {
            config.bom_validation.find_match_interval = find_match_interval;
        }
        overrides.config = Some(Box::new(config));

        let test_env = create_test_env_with_overrides(db_pool, overrides).await;

        assert!(test_env.config.bom_validation.enabled);

        test_env
    }

    async fn create_test_env_ignoring_unassigned_machines(db_pool: sqlx::PgPool) -> TestEnv {
        let mut overrides = TestEnvOverrides::default();
        let mut config = get_config();
        config.bom_validation.enabled = true;
        config.bom_validation.ignore_unassigned_machines = true;
        config.bom_validation.allow_allocation_on_validation_failure = false;
        overrides.config = Some(Box::new(config));

        create_test_env_with_overrides(db_pool, overrides).await
    }

    async fn get_machine_state(pool: &sqlx::PgPool, mh: &TestManagedHost) -> ManagedHostState {
        let machine = mh.host().db_machine(pool).await;
        machine.current_state().clone()
    }

    /// Helper: Create and assign a mismatched SKU to a machine for testing verification failures
    async fn assign_mismatched_sku(
        txn: &mut PgConnection,
        machine_id: &MachineId,
        current_sku_id: &str,
    ) -> Result<String, eyre::Error> {
        let correct_sku = db::sku::find(&mut *txn, &[current_sku_id.to_string()])
            .await?
            .pop()
            .unwrap();

        let mut wrong_sku = correct_sku.clone();
        wrong_sku.id = format!("wrong-{}", current_sku_id);
        wrong_sku.components.cpus[0].count += 1; // Make it mismatch

        db::sku::create(txn, &wrong_sku).await?;
        db::machine::unassign_sku(txn, machine_id).await?;
        db::machine::assign_sku(txn, machine_id, &wrong_sku.id).await?;

        Ok(wrong_sku.id)
    }

    /// Helper: Get machine by ID from database
    async fn get_machine_by_id(
        pool: &sqlx::PgPool,
        machine_id: &MachineId,
    ) -> Result<model::machine::AnyMachine, eyre::Error> {
        db::machine::find(
            pool,
            ObjectFilter::One(*machine_id),
            MachineSearchConfig::default(),
        )
        .await?
        .pop()
        .ok_or_else(|| eyre::eyre!("machine not found: {}", machine_id))
    }

    /// Generate an older SKU from an ingested host to check version and diff behavior.
    async fn test_match_sku_versions(
        env: &TestEnv,
        machine_id: StableHostMachineId,
        old_schema_version: u32,
    ) -> Result<(), eyre::Error> {
        let machine = db::machine::find(
            &env.pool,
            ObjectFilter::One(machine_id),
            MachineSearchConfig::default(),
        )
        .await?
        .pop()
        .unwrap();

        assert_eq!(machine.current_state(), &ManagedHostState::Ready);
        assert!(machine.config.hw_sku.is_some());

        let new_sku = db::sku::find(&env.pool, &[machine.config.hw_sku.unwrap()])
            .await?
            .pop()
            .unwrap();
        assert_eq!(new_sku.schema_version, db::sku::CURRENT_SKU_VERSION);
        assert_ne!(new_sku.components.storage.len(), 0);

        // create an older version sku from new topology data will create a backwards compatible sku
        let old_sku = db::sku::generate_sku_from_machine_at_version(
            &env.pool,
            &machine_id,
            old_schema_version,
        )
        .await?;
        assert_eq!(old_sku.schema_version, old_schema_version);

        // diff does not check version.  comparing SKUs of different versions will fail
        let diffs = model::sku::diff_skus(&old_sku, &new_sku);
        assert!(!diffs.is_empty());

        let diffs = model::sku::diff_skus(&old_sku, &old_sku);
        assert!(diffs.is_empty());

        let diffs = model::sku::diff_skus(&old_sku, &new_sku);
        assert!(!diffs.is_empty());

        Ok(())
    }

    // ==================== Core SKU Validation Tests ====================

    #[crate::sqlx_test]
    pub(in crate::tests) async fn test_sku_create(pool: sqlx::PgPool) -> Result<(), eyre::Error> {
        use carbide_test_support::Outcome::FailsWith;
        use carbide_test_support::{Case, check_cases_async};

        let mut txn = pool.txn_begin().await?;
        let rpc_sku: rpc::forge::Sku = serde_json::de::from_str(FULL_SKU_DATA)?;
        let expected_sku: Sku = rpc_sku.into();
        let expected_sku_json = serde_json::ser::to_string_pretty(&expected_sku)?;

        db::sku::create(&mut txn, &expected_sku).await?;

        let mut actual_sku = db::sku::find(&mut txn, std::slice::from_ref(&expected_sku.id))
            .await?
            .remove(0);
        // cheat the created/updated timestamps (DB sets both to now())
        actual_sku.created = expected_sku.created;
        actual_sku.updated = expected_sku.updated;

        let actual_sku_json = serde_json::ser::to_string_pretty(&actual_sku)?;

        assert_eq!(actual_sku_json, expected_sku_json);
        txn.commit().await?;

        let mut different_vendor = expected_sku.clone();
        different_vendor.id = "different-vendor-sku".to_string();
        different_vendor.components.chassis.vendor = "different vendor".to_string();
        let expected_error = format!(
            "argument is invalid: Specified SKU matches SKU with ID: {}",
            expected_sku.id
        );
        check_cases_async(
            [
                Case {
                    scenario: "identical definition",
                    input: expected_sku.clone(),
                    expect: FailsWith(expected_error.clone()),
                },
                Case {
                    scenario: "hardware match with a different informational vendor",
                    input: different_vendor,
                    expect: FailsWith(expected_error),
                },
            ],
            |candidate| {
                let pool = &pool;
                async move {
                    let mut connection = pool.acquire().await.map_err(|error| error.to_string())?;
                    db::sku::create(&mut connection, &candidate)
                        .await
                        .map_err(|error| error.to_string())
                }
            },
        )
        .await;
        assert_eq!(db::sku::get_sku_ids(&pool).await?, vec![expected_sku.id]);
        Ok(())
    }

    #[crate::sqlx_test]
    async fn test_sku_create_rejects_exact_two_drive_definition(
        pool: sqlx::PgPool,
    ) -> Result<(), eyre::Error> {
        let rpc_sku: rpc::forge::Sku = serde_json::de::from_str(FULL_SKU_DATA)?;
        let mut sku: Sku = rpc_sku.into();
        sku.components.storage[0].count = 2;

        let mut txn = pool.txn_begin().await?;
        db::sku::create(&mut txn, &sku).await?;

        let error = db::sku::create(&mut txn, &sku)
            .await
            .expect_err("reusing this ID must preserve the unique-ID error");
        assert!(
            matches!(error, DatabaseError::AlreadyFoundError { kind: "SKU", ref id } if id == &sku.id),
            "{error}"
        );

        let duplicate = Sku {
            id: "duplicate-two-drive-sku".to_string(),
            description: "different description".to_string(),
            device_type: Some("different device type".to_string()),
            ..sku.clone()
        };
        // The hardware comparison sees one drive, while this definition asks for two.
        assert!(
            db::sku::find_matching(&mut txn, &duplicate)
                .await?
                .is_none()
        );
        let error = db::sku::create(&mut txn, &duplicate)
            .await
            .expect_err("an exact two-drive definition must be rejected");
        assert_eq!(
            error.to_string(),
            format!(
                "argument is invalid: Specified SKU matches SKU with ID: {}",
                sku.id
            )
        );
        txn.commit().await?;

        assert_eq!(db::sku::get_sku_ids(&pool).await?, vec![sku.id]);
        Ok(())
    }

    #[crate::sqlx_test]
    async fn test_sku_create_preserves_exact_definition_boundaries(
        pool: sqlx::PgPool,
    ) -> Result<(), eyre::Error> {
        use carbide_test_support::Outcome::Yields;
        use carbide_test_support::{Case, check_cases_async};

        let rpc_sku: rpc::forge::Sku = serde_json::de::from_str(FULL_SKU_DATA)?;
        let mut sku: Sku = rpc_sku.into();
        sku.components.storage[0].count = 2;
        let mut second_storage = sku.components.storage[0].clone();
        second_storage.model = "another storage model".to_string();
        sku.components.storage.push(second_storage);
        let mut txn = pool.txn_begin().await?;
        db::sku::create(&mut txn, &sku).await?;
        txn.commit().await?;

        let mut different_model = sku.clone();
        different_model.id = "different-storage-model".to_string();
        different_model.components.storage[0].model = "informational model".to_string();
        let mut different_order = sku;
        different_order.id = "different-storage-order".to_string();
        different_order.components.storage.reverse();

        check_cases_async(
            [
                Case {
                    scenario: "informational storage model differs",
                    input: different_model,
                    expect: Yields(()),
                },
                Case {
                    scenario: "storage collection order differs",
                    input: different_order,
                    expect: Yields(()),
                },
            ],
            |candidate| {
                let pool = &pool;
                async move {
                    let mut txn = pool.txn_begin().await.map_err(|error| error.to_string())?;
                    db::sku::create(&mut txn, &candidate)
                        .await
                        .map_err(|error| error.to_string())?;
                    txn.commit().await.map_err(|error| error.to_string())?;
                    let saved = db::sku::find(pool, &[candidate.id])
                        .await
                        .map_err(|error| error.to_string())?;
                    assert_eq!(saved[0].components, candidate.components);
                    Ok::<(), String>(())
                }
            },
        )
        .await;
        Ok(())
    }

    #[crate::sqlx_test]
    async fn test_sku_create_preserves_cross_version_definition_matching(
        pool: sqlx::PgPool,
    ) -> Result<(), eyre::Error> {
        let rpc_sku: rpc::forge::Sku = serde_json::de::from_str(FULL_SKU_DATA)?;
        let mut candidate: Sku = rpc_sku.into();
        candidate.components.storage.clear();
        candidate
            .components
            .gpus
            .push(candidate.components.gpus[0].clone());

        let mut txn = pool.txn_begin().await?;
        // Historical rows cannot be created through the current-version-only writer.
        sqlx::query(
            "INSERT INTO machine_skus (id, description, components, schema_version)
             VALUES ('historical-definition', '', $1, 4)",
        )
        .bind(sqlx::types::Json(&candidate.components))
        .execute(&mut *txn)
        .await?;
        db::sku::create(&mut txn, &candidate).await?;
        txn.commit().await?;

        let saved = db::sku::find(&pool, &[candidate.id]).await?;
        assert_eq!(saved[0].schema_version, CURRENT_SKU_VERSION);
        assert_eq!(saved[0].components, candidate.components);
        Ok(())
    }

    #[crate::sqlx_test]
    async fn test_sku_create_distinguishes_large_persisted_memory(
        pool: sqlx::PgPool,
    ) -> Result<(), eyre::Error> {
        use std::collections::BTreeMap;

        use rpc::forge::forge_server::Forge;
        use rpc::forge::{SkuComponentMemory, SkuComponents, SkuList, SkusByIdsRequest};

        let env = create_test_env(pool).await;
        let mut expected_memory_by_id = BTreeMap::new();

        // Separate RPCs make the second create compare against a committed SKU.
        // Both totals exceed `u32`: narrow arithmetic would panic, and wrapping
        // or saturation would make them appear equal.
        for (sku_id, count) in [("first-large-memory", 2), ("second-large-memory", 4)] {
            let memory = vec![SkuComponentMemory {
                memory_type: "DDR5".to_string(),
                capacity_mb: 1_u32 << 31,
                count,
            }];
            let sku = rpc::forge::Sku {
                id: sku_id.to_string(),
                schema_version: CURRENT_SKU_VERSION,
                components: Some(SkuComponents {
                    memory: memory.clone(),
                    ..Default::default()
                }),
                ..Default::default()
            };
            let created = env
                .api
                .create_sku(tonic::Request::new(SkuList { skus: vec![sku] }))
                .await?
                .into_inner();
            assert_eq!(created.ids, vec![sku_id.to_string()]);
            expected_memory_by_id.insert(sku_id.to_string(), memory);
        }

        // Reload both definitions to check that their large values survive storage.
        let saved_skus = env
            .api
            .find_skus_by_ids(tonic::Request::new(SkusByIdsRequest {
                ids: expected_memory_by_id.keys().cloned().collect(),
            }))
            .await?
            .into_inner()
            .skus;
        assert_eq!(saved_skus.len(), expected_memory_by_id.len());
        let saved_memory_by_id = saved_skus
            .into_iter()
            .map(|sku| {
                (
                    sku.id,
                    sku.components
                        .expect("saved SKU should have components")
                        .memory,
                )
            })
            .collect::<BTreeMap<_, _>>();
        assert_eq!(saved_memory_by_id, expected_memory_by_id);

        Ok(())
    }

    #[crate::sqlx_test]
    pub(in crate::tests) async fn test_sku_create_duplicate_id_returns_already_exists(
        pool: sqlx::PgPool,
    ) -> Result<(), eyre::Error> {
        use rpc::forge::SkuList;
        use rpc::forge::forge_server::Forge;

        let env = create_test_env(pool).await;
        let sku: rpc::forge::Sku = serde_json::de::from_str(FULL_SKU_DATA)?;
        let sku_id = sku.id.clone();
        let mut conflicting_sku = sku.clone();
        conflicting_sku.components.as_mut().unwrap().cpus[0].thread_count *= 2;

        env.api
            .create_sku(tonic::Request::new(SkuList { skus: vec![sku] }))
            .await?;

        let error = env
            .api
            .create_sku(tonic::Request::new(SkuList {
                skus: vec![conflicting_sku],
            }))
            .await
            .expect_err("Creating a SKU with a duplicate ID should fail");

        assert_eq!(error.code(), tonic::Code::AlreadyExists);
        assert_eq!(error.message(), format!("SKU already exists: {sku_id}"));

        Ok(())
    }

    #[crate::sqlx_test]
    pub(in crate::tests) async fn test_sku_create_rejects_empty_id(
        pool: sqlx::PgPool,
    ) -> Result<(), eyre::Error> {
        let mut txn = pool.txn_begin().await?;
        let rpc_sku: rpc::forge::Sku = serde_json::de::from_str(FULL_SKU_DATA)?;
        let mut sku: Sku = rpc_sku.into();
        sku.id = String::new();

        let error = db::sku::create(&mut txn, &sku)
            .await
            .expect_err("Creating a SKU with an empty ID should have failed");

        assert_eq!(
            error.to_string(),
            "argument is invalid: SKU ID must not be empty"
        );
        Ok(())
    }

    #[crate::sqlx_test]
    pub(in crate::tests) async fn test_sku_delete(pool: sqlx::PgPool) -> Result<(), eyre::Error> {
        let mut txn = pool.txn_begin().await?;
        let rpc_sku: rpc::forge::Sku = serde_json::de::from_str(FULL_SKU_DATA)?;
        let expected_sku: Sku = rpc_sku.into();

        db::sku::create(&mut txn, &expected_sku).await?;
        let actual_sku = db::sku::find(&mut txn, std::slice::from_ref(&expected_sku.id))
            .await?
            .remove(0);

        db::sku::delete(&mut txn, &actual_sku.id).await?;

        match db::sku::find(&mut txn, &[expected_sku.id]).await {
            Ok(sku) => {
                if !sku.is_empty() {
                    let sku_name = sku[0].id.clone();
                    panic!("Found a SKU when querying for deleted SKU: {sku_name}")
                }
            }
            Err(carbide_error_type) => panic!("Unexpected error: {carbide_error_type}"),
        }

        Ok(())
    }

    #[crate::sqlx_test]
    async fn test_generate_sku_from_machine(pool: sqlx::PgPool) -> Result<(), eyre::Error> {
        let env = create_test_env(pool.clone()).await;
        let (machine_id, _dpu_id) = create_managed_host(&env).await.into();

        let expected_sku: Sku = serde_json::de::from_str::<rpc::forge::Sku>(SKU_DATA)?.into();

        let mut actual_sku = db::sku::generate_sku_from_machine(&pool, &machine_id).await?;
        // cheat the created/updated timestamps (DB sets both to now()) and id
        actual_sku.id = "sku id".to_string();
        actual_sku.created = expected_sku.created;
        actual_sku.updated = expected_sku.updated;

        let actual_sku_json: String = serde_json::ser::to_string_pretty(&actual_sku)?;
        tracing::info!(
            actual_sku_json = %actual_sku_json,
            "Serialized actual SKU",
        );
        let expected_sku_json = serde_json::ser::to_string_pretty(&expected_sku)?;
        tracing::info!(
            expected_sku_json = %expected_sku_json,
            "Serialized expected SKU",
        );

        assert_eq!(actual_sku_json, expected_sku_json);

        Ok(())
    }

    #[crate::sqlx_test]
    async fn test_api_happy_path(pool: sqlx::PgPool) -> Result<(), eyre::Error> {
        let env = create_test_env(pool.clone()).await;
        let (machine_id, _dpu_id) = create_managed_host(&env).await.into();
        let mut txn = pool.txn_begin().await?;

        let actual_sku = db::sku::generate_sku_from_machine(txn.as_mut(), &machine_id).await?;
        db::sku::create(&mut txn, &actual_sku).await?;
        let actual_sku = db::sku::find(&mut txn, &[actual_sku.id]).await?.remove(0);

        db::machine::assign_sku(&mut txn, &machine_id, &actual_sku.id).await?;

        let machine = db::machine::find(
            txn.as_mut(),
            ObjectFilter::One(machine_id),
            MachineSearchConfig::default(),
        )
        .await?
        .pop()
        .unwrap();
        assert_eq!(machine.config.hw_sku.unwrap(), actual_sku.id);

        db::machine::unassign_sku(&mut txn, &machine_id).await?;

        let machine = db::machine::find(
            txn.as_mut(),
            ObjectFilter::One(machine_id),
            MachineSearchConfig::default(),
        )
        .await?
        .pop()
        .unwrap();

        assert!(machine.config.hw_sku.is_none());

        let sku_id = actual_sku.id.clone();
        db::sku::delete(&mut txn, &actual_sku.id).await?;

        match db::sku::find(&mut txn, &[sku_id]).await {
            // We expect an okay result, but that it should be an empty list.
            Ok(sku) => {
                if !sku.is_empty() {
                    let sku_name = sku[0].id.clone();
                    panic!("Found a SKU when querying for deleted SKU: {sku_name}")
                }
            }
            Err(carbide_error_type) => panic!("Unexpected error: {carbide_error_type}"),
        }

        Ok(())
    }

    /// Test 1.1: Machine Creation (with auto SKU assignment)
    /// Conditions:
    /// - allow_allocation_on_validation_failure = false (standard mode)
    /// - auto_generate_missing_sku = false
    /// - auto_assign_sku_in_fixture = true (default)
    /// - no SKU assigned initially
    /// Expected: machine creation succeeds, reaches Ready state
    /// Note: Test fixture automatically generates and assigns SKU when machine enters WaitingForSkuAssignment
    #[crate::sqlx_test]
    async fn test_machine_creation_succeeds_when_not_assigned(
        pool: sqlx::PgPool,
    ) -> Result<(), eyre::Error> {
        let env = create_test_env_for_bom_validation(pool.clone(), false, None, false).await;

        let (machine_id, _dpu_id) = create_managed_host(&env).await.into();

        let machine = db::machine::find(
            &pool,
            ObjectFilter::One(machine_id),
            MachineSearchConfig::default(),
        )
        .await?
        .pop()
        .unwrap();

        // Machine should reach Ready state (test fixture generates and assigns SKU)
        assert_eq!(machine.current_state(), &ManagedHostState::Ready);
        assert!(machine.config.hw_sku.is_some());

        Ok(())
    }

    /// Test 1.2: Machine Creation (without auto SKU assignment)
    /// Conditions:
    /// - allow_allocation_on_validation_failure = false (standard mode)
    /// - auto_generate_missing_sku = false
    /// - auto_assign_sku_in_fixture = false
    /// - no SKU assigned initially
    /// Expected: machine gets stuck in WaitingForSkuAssignment, fixture returns early
    #[crate::sqlx_test]
    async fn test_machine_creation_without_auto_sku(pool: sqlx::PgPool) -> Result<(), eyre::Error> {
        let env = create_test_env_for_bom_validation(pool.clone(), false, None, false).await;

        let config = ManagedHostConfig {
            auto_assign_sku_in_fixture: false,
            ..ManagedHostConfig::default()
        };

        let mh = create_managed_host_with_config(&env, config).await;
        let (machine_id, _dpu_id) = mh.into();

        let machine = db::machine::find(
            &pool,
            ObjectFilter::One(machine_id),
            MachineSearchConfig::default(),
        )
        .await?
        .pop()
        .unwrap();

        // Machine should be stuck in WaitingForSkuAssignment (no auto SKU assignment by fixture)
        assert!(matches!(
            machine.current_state(),
            ManagedHostState::BomValidating {
                bom_validating_state: BomValidating::WaitingForSkuAssignment(_)
            }
        ));
        assert!(machine.config.hw_sku.is_none());

        Ok(())
    }

    /// An unassigned machine stays in WaitingForSkuAssignment when replacement
    /// changes its only matching SKU before the controller can assign it.
    #[crate::sqlx_test]
    async fn test_stays_in_waiting_state_when_not_assigned(
        pool: sqlx::PgPool,
    ) -> Result<(), eyre::Error> {
        // Retry immediately once the first matching definition is published.
        let env =
            create_test_env_for_bom_validation(pool.clone(), false, Some(Duration::ZERO), false)
                .await;
        let waiting = ManagedHostState::BomValidating {
            bom_validating_state: BomValidating::WaitingForSkuAssignment(BomValidatingContext {
                machine_validation_context: Some(MachineValidationContext::Discovery),
                ..Default::default()
            }),
        };
        let mh = create_managed_host_with_config(
            &env,
            ManagedHostConfig::default().with_expected_state(waiting),
        )
        .await;
        let mut txn = pool.txn_begin().await?;
        let mut sku = db::sku::generate_sku_from_machine(txn.as_mut(), &mh.host().id).await?;
        db::sku::create(&mut txn, &sku).await?;
        txn.commit().await?;
        handle_inventory_update(&pool, &env, &mh).await;
        env.run_machine_state_controller_iteration_no_requeue()
            .await;
        assert!(matches!(
            get_machine_state(&pool, &mh).await,
            ManagedHostState::BomValidating {
                bom_validating_state: BomValidating::MatchingSku(_)
            }
        ));

        // The old definition would match and immediately assign the SKU.
        sku.components.cpus[0].count += 1;
        run_bom_iteration_during_replacement(&env, &sku).await?;
        let machine = mh.host().db_machine(&pool).await;
        assert!(matches!(
            machine.current_state(),
            ManagedHostState::BomValidating {
                bom_validating_state: BomValidating::WaitingForSkuAssignment(_)
            }
        ));
        assert!(machine.config.hw_sku.is_none());

        env.run_machine_state_controller_iteration().await;
        assert_eq!(
            get_machine_state(&pool, &mh).await,
            *machine.current_state()
        );

        Ok(())
    }

    /// Test 2.2: WaitingForSkuAssignment → Manual SKU assignment
    /// Conditions:
    /// - allow_allocation_on_validation_failure = false (testing standard state machine flow)
    /// - auto_generate_missing_sku = false
    /// - machine is in WaitingForSkuAssignment state
    /// - SKU is assigned to machine
    /// Expected: transitions from WaitingForSkuAssignment to UpdatingInventory
    #[crate::sqlx_test]
    async fn test_leave_waiting_when_assigned(pool: sqlx::PgPool) -> Result<(), eyre::Error> {
        let env = create_test_env_for_bom_validation(pool.clone(), false, None, false).await;
        let managed_host_config =
            ManagedHostConfig::default().with_expected_state(ManagedHostState::BomValidating {
                bom_validating_state: BomValidating::WaitingForSkuAssignment(
                    BomValidatingContext {
                        machine_validation_context: Some(MachineValidationContext::Discovery),
                        ..BomValidatingContext::default()
                    },
                ),
            });

        let mh = create_managed_host_with_config(&env, managed_host_config).await;
        let machine_id = mh.host().id;

        let mut txn = pool.txn_begin().await?;

        let actual_sku = db::sku::generate_sku_from_machine(txn.as_mut(), &machine_id).await?;
        db::sku::create(&mut txn, &actual_sku).await?;

        db::machine::assign_sku(&mut txn, &machine_id, &actual_sku.id).await?;

        txn.commit().await?;

        // once the sku is assigned, the state machine should move to update inventory before it verifies it.
        env.run_machine_state_controller_iteration().await;

        let machine = mh.host().db_machine(&pool).await;
        assert!(matches!(
            machine.current_state(),
            ManagedHostState::BomValidating {
                bom_validating_state: BomValidating::UpdatingInventory(_)
            }
        ));

        Ok(())
    }

    /// Test 2.3: WaitingForSkuAssignment with allow_allocation=false
    /// Conditions:
    /// - allow_allocation_on_validation_failure = false
    /// - auto_generate_missing_sku = false
    /// - auto_assign_sku_in_fixture = false
    /// - machine starts from default state, no SKU
    /// Expected: machine enters WaitingForSkuAssignment and stays stuck
    #[crate::sqlx_test]
    async fn test_stuck_in_waiting_without_sku(pool: sqlx::PgPool) -> Result<(), eyre::Error> {
        let env = create_test_env_for_bom_validation(pool.clone(), false, None, false).await;

        let mut config =
            ManagedHostConfig::default().with_expected_state(ManagedHostState::BomValidating {
                bom_validating_state: BomValidating::WaitingForSkuAssignment(
                    BomValidatingContext {
                        machine_validation_context: Some(MachineValidationContext::Discovery),
                        ..BomValidatingContext::default()
                    },
                ),
            });
        config.auto_assign_sku_in_fixture = false;

        let mh = create_managed_host_with_config(&env, config).await;

        let machine = mh.host().db_machine(&pool).await;

        // Machine should be stuck in WaitingForSkuAssignment
        assert!(
            matches!(
                machine.current_state(),
                ManagedHostState::BomValidating {
                    bom_validating_state: BomValidating::WaitingForSkuAssignment(_)
                }
            ),
            "Machine should be stuck in WaitingForSkuAssignment"
        );
        assert!(machine.config.hw_sku.is_none());

        Ok(())
    }

    /// Test 2.4: WaitingForSkuAssignment with allow_allocation_on_validation_failure=true
    /// Conditions:
    /// - allow_allocation_on_validation_failure = true
    /// - auto_generate_missing_sku = false
    /// - auto_assign_sku_in_fixture = false
    /// Expected: machine enters WaitingForSkuAssignment because no SKU validation occurred
    #[crate::sqlx_test]
    async fn test_allow_allocation_does_not_bypass_unassigned_sku(
        pool: sqlx::PgPool,
    ) -> Result<(), eyre::Error> {
        let env = create_test_env_for_bom_validation(pool.clone(), true, None, false).await;

        let mut config =
            ManagedHostConfig::default().with_expected_state(ManagedHostState::BomValidating {
                bom_validating_state: BomValidating::WaitingForSkuAssignment(
                    BomValidatingContext {
                        machine_validation_context: Some(MachineValidationContext::Discovery),
                        ..BomValidatingContext::default()
                    },
                ),
            });
        config.auto_assign_sku_in_fixture = false;

        let mh = create_managed_host_with_config(&env, config).await;
        let machine = mh.host().db_machine(&pool).await;

        assert!(matches!(
            machine.current_state(),
            ManagedHostState::BomValidating {
                bom_validating_state: BomValidating::WaitingForSkuAssignment(_)
            }
        ));
        assert!(machine.config.hw_sku.is_none());

        Ok(())
    }

    /// Test 2.5: Machine creation with ignore_unassigned_machines=true
    /// Conditions:
    /// - ignore_unassigned_machines = true
    /// - no SKU is assigned
    /// Expected: machine reaches Ready state without an assigned SKU
    #[crate::sqlx_test]
    async fn test_ignore_unassigned_machines_bypasses_unassigned_sku(
        pool: sqlx::PgPool,
    ) -> Result<(), eyre::Error> {
        let env = create_test_env_ignoring_unassigned_machines(pool.clone()).await;
        let config = ManagedHostConfig {
            auto_assign_sku_in_fixture: false,
            ..ManagedHostConfig::default()
        };

        let mh = create_managed_host_with_config(&env, config).await;
        let machine = mh.host().db_machine(&pool).await;

        assert_eq!(machine.current_state(), &ManagedHostState::Ready);
        assert!(machine.config.hw_sku.is_none());
        assert!(
            machine
                .status
                .hw_sku
                .is_some_and(|status| status.last_match_attempt.is_some())
        );

        Ok(())
    }

    /// Test 3.1: SkuMissing State → stays in SkuMissing
    /// Conditions:
    /// - allow_allocation_on_validation_failure = false (testing standard state machine flow from SkuMissing state)
    /// - auto_generate_missing_sku = false
    /// - machine has assigned SKU but SKU doesn't exist in database
    /// Expected: machine stays in SkuMissing state until SKU is created
    #[crate::sqlx_test]
    async fn test_stays_in_missing_state_when_assigned_sku_is_missing(
        pool: sqlx::PgPool,
    ) -> Result<(), eyre::Error> {
        let env = create_test_env_for_bom_validation(pool.clone(), false, None, false).await;

        let managed_host_config =
            ManagedHostConfig::default().with_expected_state(ManagedHostState::BomValidating {
                bom_validating_state: BomValidating::SkuMissing(BomValidatingContext {
                    machine_validation_context: Some(MachineValidationContext::Discovery),
                    ..BomValidatingContext::default()
                }),
            });

        let mut txn = pool.txn_begin().await?;
        db::expected_machine::create(
            &mut txn,
            ExpectedMachine {
                id: None,
                bmc_mac_address: managed_host_config.bmc_mac_address,
                data: ExpectedMachineData {
                    bmc_username: "admin".to_string(),
                    bmc_password: "password".to_string(),
                    serial_number: "1234567890".to_string(),
                    fallback_dpu_serial_numbers: vec![],
                    metadata: Metadata::new_with_default_name(),
                    sku_id: Some("no-sku".to_string()),
                    default_pause_ingestion_and_poweron: None,
                    interfaces: vec![],
                    rack_id: None,
                    dpf_enabled: Some(true),
                    bmc_ip_address: None,
                    bmc_retain_credentials: None,
                    dpu_policy: Default::default(),
                    bmc_ip_allocation: Default::default(),
                    host_lifecycle_profile: Default::default(),
                    server_name: None,
                    replace_dpu_loopbacks: false,
                },
            },
        )
        .await?;
        txn.commit().await?;

        let mh = create_managed_host_with_config(&env, managed_host_config).await;

        // Verify machine stays stuck in SkuMissing state (run state machine multiple times to ensure it doesn't progress)
        env.run_machine_state_controller_iteration().await;
        env.run_machine_state_controller_iteration().await;
        env.run_machine_state_controller_iteration().await;

        let mut txn = pool.txn_begin().await?;
        let machine = mh.host().db_machine(&mut txn).await;
        let machine_id = mh.host().id;

        assert!(matches!(
            machine.current_state(),
            ManagedHostState::BomValidating {
                bom_validating_state: BomValidating::SkuMissing(_)
            }
        ));

        let mut sku = db::sku::generate_sku_from_machine(txn.as_mut(), &machine_id).await?;
        sku.id = "no-sku".to_string();

        db::sku::create(&mut txn, &sku).await?;

        txn.commit().await?;

        handle_inventory_update(&pool, &env, &mh).await;

        env.run_machine_state_controller_iteration_until_state_condition(&machine_id, 10, |m| {
            matches!(m.current_state(), ManagedHostState::Validation { .. })
        })
        .await;

        // Complete machine validation process (see "Test Pattern Notes" at top of file)
        mh.host().reboot_completed().await;
        env.run_machine_state_controller_iteration().await; // Process reboot event
        mh.machine_validation_completed().await;
        env.run_machine_state_controller_iteration().await; // Process validation completion
        mh.host().reboot_completed().await;

        // run until ready
        env.run_machine_state_controller_iteration_until_state_matches(
            &machine_id,
            20,
            ManagedHostState::Ready,
        )
        .await;

        Ok(())
    }

    /// Test 3.2: SkuMissing → transitions to WaitingForSkuAssignment when SKU ID is removed
    /// Conditions:
    /// - allow_allocation_on_validation_failure = false (standard mode)
    /// - auto_generate_missing_sku = false
    /// - machine is in SkuMissing state but then SKU ID is removed
    /// Expected: machine transitions to WaitingForSkuAssignment
    #[crate::sqlx_test]
    async fn test_proceeds_when_sku_missing(pool: sqlx::PgPool) -> Result<(), eyre::Error> {
        let env = create_test_env_for_bom_validation(pool.clone(), false, None, false).await;

        let managed_host_config =
            ManagedHostConfig::default().with_expected_state(ManagedHostState::BomValidating {
                bom_validating_state: BomValidating::SkuMissing(BomValidatingContext {
                    machine_validation_context: Some(MachineValidationContext::Discovery),
                    ..BomValidatingContext::default()
                }),
            });

        let mut txn = pool.txn_begin().await?;
        db::expected_machine::create(
            &mut txn,
            ExpectedMachine {
                id: None,
                bmc_mac_address: managed_host_config.bmc_mac_address,
                data: ExpectedMachineData {
                    bmc_username: "admin".to_string(),
                    bmc_password: "password".to_string(),
                    serial_number: "1234567890".to_string(),
                    fallback_dpu_serial_numbers: vec![],
                    metadata: Metadata::new_with_default_name(),
                    sku_id: Some("no-sku-missing".to_string()),
                    default_pause_ingestion_and_poweron: None,
                    interfaces: vec![],
                    rack_id: None,
                    dpf_enabled: Some(true),
                    bmc_ip_address: None,
                    bmc_retain_credentials: None,
                    dpu_policy: Default::default(),
                    bmc_ip_allocation: Default::default(),
                    host_lifecycle_profile: Default::default(),
                    server_name: None,
                    replace_dpu_loopbacks: false,
                },
            },
        )
        .await?;
        txn.commit().await?;

        let mh = create_managed_host_with_config(&env, managed_host_config).await;
        let machine_id = mh.host().id;

        // Remove the SKU assignment from the machine
        let mut txn = pool.txn_begin().await?;
        db::machine::unassign_sku(&mut txn, &machine_id).await?;
        txn.commit().await?;

        // Run state controller - should transition to WaitingForSkuAssignment
        env.run_machine_state_controller_iteration().await;

        let machine = mh.host().db_machine(&pool).await;

        // Should transition to WaitingForSkuAssignment when SKU ID is removed
        assert!(matches!(
            machine.current_state(),
            ManagedHostState::BomValidating {
                bom_validating_state: BomValidating::WaitingForSkuAssignment(_)
            }
        ));

        Ok(())
    }

    /// Test 3.3: SkuMissing → auto-generates SKU
    /// Conditions:
    /// - allow_allocation_on_validation_failure = false (testing standard state machine flow from SkuMissing state)
    /// - auto_generate_missing_sku = true
    /// - machine has assigned SKU but SKU doesn't exist in database
    /// Expected: SKU is auto-generated, machine proceeds to verification and reaches Ready
    #[crate::sqlx_test]
    async fn test_auto_generates_sku_when_missing(pool: sqlx::PgPool) -> Result<(), eyre::Error> {
        let env = create_test_env_for_bom_validation(pool.clone(), false, None, true).await;

        let managed_host_config =
            ManagedHostConfig::default().with_expected_state(ManagedHostState::BomValidating {
                bom_validating_state: BomValidating::SkuMissing(BomValidatingContext {
                    machine_validation_context: Some(MachineValidationContext::Discovery),
                    ..BomValidatingContext::default()
                }),
            });

        let mut txn = pool.txn_begin().await?;
        db::expected_machine::create(
            &mut txn,
            ExpectedMachine {
                id: None,
                bmc_mac_address: managed_host_config.bmc_mac_address,
                data: ExpectedMachineData {
                    bmc_username: "admin".to_string(),
                    bmc_password: "password".to_string(),
                    serial_number: "1234567890".to_string(),
                    fallback_dpu_serial_numbers: vec![],
                    metadata: Metadata::new_with_default_name(),
                    sku_id: Some("no-sku".to_string()),
                    default_pause_ingestion_and_poweron: None,
                    interfaces: vec![],
                    rack_id: None,
                    dpf_enabled: Some(true),
                    bmc_ip_address: None,
                    bmc_retain_credentials: None,
                    dpu_policy: Default::default(),
                    bmc_ip_allocation: Default::default(),
                    host_lifecycle_profile: Default::default(),
                    server_name: None,
                    replace_dpu_loopbacks: false,
                },
            },
        )
        .await?;
        txn.commit().await?;

        let mh = create_managed_host_with_config(&env, managed_host_config).await;
        let machine_id = mh.host().id;

        let machine = mh.host().db_machine(&pool).await;

        assert!(matches!(
            machine.current_state(),
            ManagedHostState::BomValidating {
                bom_validating_state: BomValidating::SkuMissing(_)
            }
        ));

        // Auto-gen enabled: SKU should be auto-generated
        handle_inventory_update(&pool, &env, &mh).await;

        env.run_machine_state_controller_iteration_until_state_condition(&machine_id, 10, |m| {
            matches!(m.current_state(), ManagedHostState::Validation { .. })
        })
        .await;

        // Process machine validation events (each iteration processes the event above it)
        mh.host().reboot_completed().await;
        env.run_machine_state_controller_iteration().await;
        mh.machine_validation_completed().await;
        env.run_machine_state_controller_iteration().await;
        mh.host().reboot_completed().await;

        // Should reach Ready state
        env.run_machine_state_controller_iteration_until_state_matches(
            &machine_id,
            20,
            ManagedHostState::Ready,
        )
        .await;

        Ok(())
    }

    /// Test 3.4: SkuMissing → Escapes to MachineValidation with allow_allocation_on_validation_failure=true
    /// Conditions:
    /// - allow_allocation_on_validation_failure = true (allow machines to escape from failed states)
    /// - auto_generate_missing_sku = false
    /// - machine has assigned SKU but SKU doesn't exist in database
    /// Expected: Machine escapes SkuMissing state and proceeds to MachineValidation/Ready
    #[crate::sqlx_test]
    async fn test_allow_allocation_escapes_from_sku_missing(
        pool: sqlx::PgPool,
    ) -> Result<(), eyre::Error> {
        let env = create_test_env_for_bom_validation(pool.clone(), true, None, false).await;

        let managed_host_config =
            ManagedHostConfig::default().with_expected_state(ManagedHostState::BomValidating {
                bom_validating_state: BomValidating::SkuMissing(BomValidatingContext {
                    machine_validation_context: Some(MachineValidationContext::Discovery),
                    ..BomValidatingContext::default()
                }),
            });

        let mut txn = pool.txn_begin().await?;
        db::expected_machine::create(
            &mut txn,
            ExpectedMachine {
                id: None,
                bmc_mac_address: managed_host_config.bmc_mac_address,
                data: ExpectedMachineData {
                    bmc_username: "admin".to_string(),
                    bmc_password: "password".to_string(),
                    serial_number: "1234567890".to_string(),
                    fallback_dpu_serial_numbers: vec![],
                    metadata: Metadata::new_with_default_name(),
                    sku_id: Some("non-existent-sku".to_string()),
                    default_pause_ingestion_and_poweron: None,
                    interfaces: vec![],
                    rack_id: None,
                    dpf_enabled: Some(true),
                    bmc_ip_address: None,
                    bmc_retain_credentials: None,
                    dpu_policy: Default::default(),
                    bmc_ip_allocation: Default::default(),
                    host_lifecycle_profile: Default::default(),
                    server_name: None,
                    replace_dpu_loopbacks: false,
                },
            },
        )
        .await?;
        txn.commit().await?;

        let mh = create_managed_host_with_config(&env, managed_host_config).await;
        let machine_id = mh.host().id;

        let machine = mh.host().db_machine(&pool).await;

        assert!(matches!(
            machine.current_state(),
            ManagedHostState::BomValidating {
                bom_validating_state: BomValidating::SkuMissing(_)
            }
        ));

        // With allow_allocation_on_validation_failure=true, machine should escape SkuMissing
        // and proceed to MachineValidation
        env.run_machine_state_controller_iteration_until_state_condition(&machine_id, 10, |m| {
            matches!(m.current_state(), ManagedHostState::Validation { .. })
        })
        .await;

        // Process machine validation events (each iteration processes the event above it)
        mh.host().reboot_completed().await;
        env.run_machine_state_controller_iteration().await;
        mh.machine_validation_completed().await;
        env.run_machine_state_controller_iteration().await;
        mh.host().reboot_completed().await;

        // Should reach Ready state
        env.run_machine_state_controller_iteration_until_state_matches(
            &machine_id,
            20,
            ManagedHostState::Ready,
        )
        .await;

        Ok(())
    }

    /// Test 4.1: SKU Verification Success → MachineValidation
    /// Conditions:
    /// - allow_allocation_on_validation_failure = false (standard mode)
    /// - auto_generate_missing_sku = false
    /// - machine validation context = "Discovery"
    /// - SKU is assigned and verified
    /// Expected: the BOM decision commits before a concurrent replacement can request verification.
    #[crate::sqlx_test]
    async fn test_discovery_moves_to_machine_validation_state(
        pool: sqlx::PgPool,
    ) -> Result<(), eyre::Error> {
        use rpc::forge::forge_server::Forge;

        let env = create_test_env_for_bom_validation(pool.clone(), false, None, false).await;
        let managed_host_config =
            ManagedHostConfig::default().with_expected_state(ManagedHostState::BomValidating {
                bom_validating_state: BomValidating::WaitingForSkuAssignment(
                    BomValidatingContext {
                        machine_validation_context: Some(MachineValidationContext::Discovery),
                        ..BomValidatingContext::default()
                    },
                ),
            });

        let mh = create_managed_host_with_config(&env, managed_host_config).await;
        let machine_id = mh.host().id;

        let mut txn = pool.txn_begin().await?;

        let actual_sku = db::sku::generate_sku_from_machine(txn.as_mut(), &machine_id).await?;
        db::sku::create(&mut txn, &actual_sku).await?;

        db::machine::assign_sku(&mut txn, &machine_id, &actual_sku.id).await?;

        txn.commit().await?;

        handle_inventory_update(&pool, &env, &mh).await;

        env.run_machine_state_controller_iteration().await;

        let state = get_machine_state(&pool, &mh).await;
        assert!(matches!(
            state,
            ManagedHostState::BomValidating {
                bom_validating_state: BomValidating::VerifyingSku(_)
            }
        ));

        // Pause the controller's actual state write after verifying the original SKU.
        // At that point replacement must still wait on the BOM transaction.
        let mut gate = pool.txn_begin().await?;
        sqlx::query("LOCK TABLE machine_state_history IN SHARE MODE")
            .execute(gate.as_mut())
            .await?;
        let gate_pid = sqlx::query_scalar("SELECT pg_backend_pid()")
            .fetch_one(gate.as_mut())
            .await?;
        let bom = env.run_machine_state_controller_iteration_no_requeue();
        tokio::pin!(bom);
        let bom_pid = pending_at(
            bom.as_mut(),
            &pool,
            gate_pid,
            "INSERT INTO machine_state_history",
        )
        .await;
        let mut changed_sku = actual_sku;
        changed_sku.components.cpus[0].count += 1;
        let replacement = env.api.replace_sku(tonic::Request::new(changed_sku.into()));
        tokio::pin!(replacement);
        pending_at(
            replacement.as_mut(),
            &pool,
            bom_pid,
            "LOCK TABLE machine_skus IN ACCESS EXCLUSIVE MODE",
        )
        .await;
        gate.commit().await?;
        let ((), replaced) = tokio::join!(bom, replacement);
        replaced?;

        let machine = mh.host().db_machine(&pool).await;
        assert!(machine.is_sku_verification_requested());
        assert!(matches!(
            machine.current_state(),
            ManagedHostState::Validation {
                validation_state: ValidationState::MachineValidation {
                    machine_validation: MachineValidatingState::RebootHost { .. }
                }
            }
        ));
        env.run_machine_state_controller_iteration().await;
        let state = get_machine_state(&pool, &mh).await;
        assert!(matches!(
            state,
            ManagedHostState::Validation {
                validation_state: ValidationState::MachineValidation {
                    machine_validation: MachineValidatingState::MachineValidating { .. }
                }
            }
        ));

        Ok(())
    }

    /// Commit a revision from an ahead-of-clock Core while a SKU RPC waits on Ready.
    ///
    /// # Arguments
    /// * `pool` - Database shared with the request under test.
    /// * `host_id` - Ready machine whose history and state rows the writer holds.
    /// * `next_state` - Revision that the waiting request must use when checking eligibility.
    /// * `request` - Public SKU action or replacement whose machine-row lock wait is observed.
    async fn transition_ready_while_sku_request_waits<F: Future>(
        pool: &sqlx::PgPool,
        host_id: &HostMachineId,
        next_state: &ManagedHostState,
        request: F,
    ) -> F::Output {
        let mut writer = pool.txn_begin().await.unwrap();
        db::machine::lock_machine_state_history(&mut writer, host_id)
            .await
            .unwrap();
        assert_eq!(
            db::machine::lock_managed_host_state(&mut writer, host_id)
                .await
                .unwrap(),
            Some(ManagedHostState::Ready)
        );
        let writer_pid = sqlx::query_scalar("SELECT pg_backend_pid()")
            .fetch_one(writer.as_mut())
            .await
            .unwrap();
        tokio::pin!(request);
        pending_at(request.as_mut(), pool, writer_pid, "FOR NO KEY UPDATE").await;
        // This writer already owns the machine. Read its revision directly so
        // a catalog replacement waiting here never needs to release its SKU lock.
        let version: config_version::ConfigVersion =
            sqlx::query_scalar("SELECT controller_state_version FROM machines WHERE id = $1")
                .bind(host_id)
                .fetch_one(writer.as_mut())
                .await
                .unwrap();
        let fast_time = chrono::Utc::now() + chrono::TimeDelta::minutes(5);
        let fast_version = format!(
            "V{}-T{}",
            version.version_nr() + 1,
            fast_time.timestamp_micros()
        )
        .parse()
        .unwrap();
        assert_eq!(
            db::machine::try_update_controller_state(
                writer.as_mut(),
                host_id,
                version,
                fast_version,
                next_state,
            )
            .await
            .unwrap(),
            db::ConditionalWrite::Applied(())
        );
        writer.commit().await.unwrap();
        request.await
    }

    /// A non-force SKU edit or verification waiting on Ready must see the committed NIC update.
    #[crate::sqlx_test]
    async fn sku_requests_recheck_eligibility_after_ready(
        pool: sqlx::PgPool,
    ) -> Result<(), eyre::Error> {
        use model::machine::nic_firmware::{NicFirmwareBaselineContinuation, NicFirmwarePurpose};
        use rpc::forge::forge_server::Forge;
        use rpc::forge::{RemoveSkuRequest, SkuMachinePair};
        use tonic::Request;

        let env = create_test_env_for_bom_validation(pool.clone(), false, None, false).await;
        let host = create_managed_host(&env).await;
        let id = host.host().id;
        let sku_id = host.host().db_machine(&pool).await.config.hw_sku.unwrap();
        // Preserve an earlier real request so a rejected call cannot clear or replace its marker.
        env.api
            .verify_sku_for_machine(Request::new(id.into()))
            .await?;
        let mut operation = model::test_support::nic_firmware::operation();
        operation.purpose = NicFirmwarePurpose::Baseline {
            continuation: NicFirmwareBaselineContinuation::InitialPreparation {
                skip_reboot_wait: true,
            },
        };
        let updating = ManagedHostState::NicFirmwareUpdating { operation };
        let saved_assignment = || {
            sqlx::query_as::<_, (Option<String>, Option<serde_json::Value>)>(
                "SELECT hw_sku, hw_sku_status FROM machines WHERE id = $1",
            )
            .bind(id)
            .fetch_one(&pool)
        };
        for (assigned, rejected_action, request) in [
            // An unlocked Ready read would permit assigning this valid SKU.
            (
                false,
                "assigning a SKU",
                env.api
                    .assign_sku_to_machine(Request::new(SkuMachinePair {
                        machine_id: Some(id.into()),
                        sku_id: sku_id.clone(),
                        force: false,
                    }))
                    .boxed(),
            ),
            // An accepted verification would replace the saved request.
            (
                true,
                "machine SKU verification",
                env.api
                    .verify_sku_for_machine(Request::new(id.into()))
                    .boxed(),
            ),
            // A stale removal could clear the existing assignment during the update.
            (
                true,
                "removing SKU association",
                env.api
                    .remove_sku_association(Request::new(RemoveSkuRequest {
                        machine_id: Some(id.into()),
                        force: false,
                    }))
                    .boxed(),
            ),
        ] {
            let mut setup = pool.txn_begin().await?;
            db::machine::update_state(&mut setup, &id, &ManagedHostState::Ready).await?;
            if assigned {
                db::machine::assign_sku(&mut setup, &id, &sku_id).await?;
            } else {
                db::machine::unassign_sku(&mut setup, &id).await?;
            }
            setup.commit().await?;
            let before = saved_assignment().await?;
            let error = transition_ready_while_sku_request_waits(&pool, &id, &updating, request)
                .await
                .expect_err(rejected_action);
            assert_eq!(error.code(), tonic::Code::FailedPrecondition);
            assert!(error.message().contains(rejected_action), "{error}");
            assert_eq!(saved_assignment().await?, before, "{rejected_action}");
            assert_eq!(get_machine_state(&pool, &host).await, updating);
        }
        Ok(())
    }

    /// An assignment waiting on a predecessor's replacement leaves the machine
    /// row available for that writer's final verification request.
    #[crate::sqlx_test]
    async fn sku_assignment_waits_for_catalog_before_locking_machine(
        pool: sqlx::PgPool,
    ) -> Result<(), eyre::Error> {
        use rpc::forge::SkuMachinePair;
        use rpc::forge::forge_server::Forge;

        let env = create_test_env_for_bom_validation(pool.clone(), false, None, false).await;
        let host = create_managed_host(&env).await;
        let id = host.host().id;
        let sku_id = host.host().db_machine(&pool).await.config.hw_sku.unwrap();
        let mut replacement = pool.txn_begin().await?;
        sqlx::query("LOCK TABLE machine_skus IN ACCESS EXCLUSIVE MODE")
            .execute(replacement.as_mut())
            .await?;
        let blocker = sqlx::query_scalar("SELECT pg_backend_pid()")
            .fetch_one(replacement.as_mut())
            .await?;

        // Force makes an existing assignment eligible for reassignment to this catalog entry.
        let assignment = env
            .api
            .assign_sku_to_machine(tonic::Request::new(SkuMachinePair {
                machine_id: Some(id.into()),
                sku_id: sku_id.clone(),
                force: true,
            }));
        tokio::pin!(assignment);
        pending_at(assignment.as_mut(), &pool, blocker, "FROM machine_skus").await;
        assert!(
            db::machine::try_lock_by_id_for_no_key_update(replacement.as_mut(), &id.into()).await?
        );
        replacement.commit().await?;
        assignment.await?;

        let machine = host.host().db_machine(&pool).await;
        assert_eq!(machine.config.hw_sku.as_deref(), Some(sku_id.as_str()));
        assert!(machine.is_sku_verification_requested());
        Ok(())
    }

    /// Test 4.2: Manual re-verify skips MachineValidation
    /// Conditions:
    /// - allow_allocation_on_validation_failure = false (standard mode)
    /// - auto_generate_missing_sku = false
    /// - A public verification request waits for a Ready revision.
    /// Expected: machine skips MachineValidation and goes directly to Ready state
    #[crate::sqlx_test]
    async fn test_manual_verify_skips_machine_validation(
        pool: sqlx::PgPool,
    ) -> Result<(), eyre::Error> {
        use rpc::forge::forge_server::Forge;

        let env = create_test_env_for_bom_validation(pool.clone(), false, None, false).await;
        let mh = create_managed_host(&env).await;
        let machine_id = mh.host().id;
        let verify = env
            .api
            .verify_sku_for_machine(tonic::Request::new(machine_id.into()));
        transition_ready_while_sku_request_waits(
            &pool,
            &machine_id,
            &ManagedHostState::Ready,
            verify,
        )
        .await?;
        let machine = mh.host().db_machine(&pool).await;
        let sku = machine.status.hw_sku.as_ref().unwrap();
        assert!(sku.verify_request_time.unwrap() < machine.current_version().timestamp());
        assert!(machine.is_sku_verification_requested());

        handle_inventory_update(&pool, &env, &mh).await;
        env.run_machine_state_controller_iteration().await;
        let mut state = get_machine_state(&pool, &mh).await;
        assert!(matches!(
            state,
            ManagedHostState::BomValidating {
                bom_validating_state: BomValidating::VerifyingSku(..)
            }
        ));

        for _ in 0..20 {
            env.run_machine_state_controller_iteration().await;
            state = get_machine_state(&pool, &mh).await;
            assert!(!matches!(
                state,
                ManagedHostState::Validation {
                    validation_state: ValidationState::MachineValidation { .. }
                }
            ));
            if state == ManagedHostState::Ready {
                break;
            }
        }

        assert_eq!(state, ManagedHostState::Ready);
        let ready = mh.host().db_machine(&pool).await;
        assert!(!ready.is_sku_verification_requested());

        Ok(())
    }

    /// Test 4.3: Manual verify from failed to passed skips MachineValidation
    /// Conditions:
    /// - allow_allocation_on_validation_failure = false (required: ensures machine stays in SkuVerificationFailed
    ///   state waiting for manual fix, rather than escaping back to Ready)
    /// - auto_generate_missing_sku = * (not relevant - SKUs are manually created)
    /// - machine initially assigned wrong SKU (verification fails → SkuVerificationFailed)
    /// - then assigned correct SKU with manual verify request
    /// Expected: machine skips MachineValidation and goes directly to Ready
    #[crate::sqlx_test]
    async fn test_manual_verify_to_failed_to_passed_skips_machine_validation(
        pool: sqlx::PgPool,
    ) -> Result<(), eyre::Error> {
        let env = create_test_env_for_bom_validation(pool.clone(), false, None, false).await;

        let mh = create_managed_host(&env).await;

        let state = get_machine_state(&pool, &mh).await;

        assert!(matches!(state, ManagedHostState::Ready));

        let mut txn = pool.txn_begin().await?;

        let machine = mh.host().db_machine(&mut txn).await;
        let machine_id = mh.host().id;

        let original_sku = db::sku::find(&mut txn, &[machine.config.hw_sku.clone().unwrap()])
            .await?
            .pop()
            .unwrap();

        tracing::info!(
            original_sku = ?original_sku,
            "Original SKU before mismatch",
        );

        let mut broken_sku = original_sku.clone();
        broken_sku.id = "Broken SKU".to_string();
        broken_sku.components.cpus[0].count += 1;

        db::sku::create(&mut txn, &broken_sku).await?;

        tracing::info!(
            broken_sku = ?broken_sku,
            "Broken SKU after mismatch",
        );

        db::machine::unassign_sku(&mut txn, &machine_id).await?;
        db::machine::assign_sku(&mut txn, &machine_id, &broken_sku.id).await?;

        db::machine::update_sku_status_verify_request_time(&mut txn, &machine_id).await?;

        txn.commit().await?;

        handle_inventory_update(&pool, &env, &mh).await;

        env.run_machine_state_controller_iteration_until_state_condition(
            &machine_id,
            3,
            |machine| {
                assert!(!matches!(
                    machine.current_state(),
                    ManagedHostState::Validation {
                        validation_state: ValidationState::MachineValidation {
                            machine_validation: MachineValidatingState::MachineValidating { .. }
                        },
                    }
                ));
                matches!(
                    machine.current_state(),
                    ManagedHostState::BomValidating {
                        bom_validating_state: BomValidating::SkuVerificationFailed(
                            BomValidatingContext { .. },
                        ),
                    }
                )
            },
        )
        .await;

        let mut txn = pool.txn_begin().await?;

        db::machine::unassign_sku(&mut txn, &machine_id).await?;
        db::machine::assign_sku(&mut txn, &machine_id, &original_sku.id).await?;

        db::machine::update_sku_status_verify_request_time(&mut txn, &machine_id).await?;
        txn.commit().await?;

        handle_inventory_update(&pool, &env, &mh).await;

        env.run_machine_state_controller_iteration_until_state_condition(
            &machine_id,
            3,
            |machine| {
                assert!(!matches!(
                    machine.current_state(),
                    ManagedHostState::Validation {
                        validation_state: ValidationState::MachineValidation {
                            machine_validation: MachineValidatingState::MachineValidating { .. }
                        }
                    }
                ));
                matches!(
                    machine.current_state(),
                    ManagedHostState::HostInit {
                        machine_state: MachineState::Discovered { .. },
                    },
                )
            },
        )
        .await;
        mh.host().forge_agent_control().await;

        let mut state = get_machine_state(&pool, &mh).await;
        for _ in 0..3 {
            env.run_machine_state_controller_iteration().await;

            state = get_machine_state(&pool, &mh).await;
            assert!(!matches!(
                state,
                ManagedHostState::Validation {
                    validation_state: ValidationState::MachineValidation {
                        machine_validation: MachineValidatingState::MachineValidating { .. }
                    }
                }
            ));
            if state == ManagedHostState::Ready {
                break;
            }
        }

        assert_eq!(state, ManagedHostState::Ready);
        Ok(())
    }

    /// An assigned machine fails verification against a replacement that
    /// changes its expected CPU count while verification is pending.
    #[crate::sqlx_test]
    async fn test_stays_in_failed_when_verification_fails(
        pool: sqlx::PgPool,
    ) -> Result<(), eyre::Error> {
        let env = create_test_env_for_bom_validation(pool.clone(), false, None, false).await;

        let mh = create_managed_host(&env).await;
        let machine_id = mh.host().id;

        let mut txn = pool.txn_begin().await?;
        let sku_id = mh.host().db_machine(&mut txn).await.config.hw_sku.unwrap();
        let mut sku = db::sku::find(&mut txn, &[sku_id]).await?.pop().unwrap();
        db::machine::update_sku_status_verify_request_time(&mut txn, &machine_id).await?;
        txn.commit().await?;

        handle_inventory_update(&pool, &env, &mh).await;

        env.run_machine_state_controller_iteration_no_requeue()
            .await;
        assert!(matches!(
            get_machine_state(&pool, &mh).await,
            ManagedHostState::BomValidating {
                bom_validating_state: BomValidating::VerifyingSku(_)
            }
        ));

        // The original definition would pass. Only the replacement expects two CPUs.
        sku.components.cpus[0].count += 1;
        run_bom_iteration_during_replacement(&env, &sku).await?;
        let machine = get_machine_by_id(&pool, &machine_id).await?;
        assert!(matches!(
            machine.current_state(),
            ManagedHostState::BomValidating {
                bom_validating_state: BomValidating::SkuVerificationFailed(_)
            }
        ));
        assert_eq!(
            machine.sku_validation_health_report().unwrap().alerts[0].message,
            "Number of CPUs (1) does not match expected (2)"
        );

        Ok(())
    }

    /// Test 5.1a: Assigned SKU verification failure with ignore_unassigned_machines=true
    /// Conditions:
    /// - ignore_unassigned_machines = true
    /// - allow_allocation_on_validation_failure = false
    /// - machine has an assigned SKU that does not match hardware
    /// Expected: machine enters SkuVerificationFailed and remains unallocatable
    #[crate::sqlx_test]
    async fn test_ignore_unassigned_machines_does_not_bypass_assigned_sku_verification(
        pool: sqlx::PgPool,
    ) -> Result<(), eyre::Error> {
        let env = create_test_env_ignoring_unassigned_machines(pool.clone()).await;

        let mh = create_managed_host(&env).await;
        let machine_id = mh.host().id;

        let mut txn = pool.txn_begin().await?;
        let current_sku = db::sku::generate_sku_from_machine(txn.as_mut(), &machine_id).await?;
        db::sku::create(&mut txn, &current_sku).await?;
        assign_mismatched_sku(&mut txn, &machine_id, &current_sku.id).await?;
        db::machine::update_sku_status_verify_request_time(&mut txn, &machine_id).await?;
        txn.commit().await?;

        handle_inventory_update(&pool, &env, &mh).await;
        env.run_machine_state_controller_iteration().await;
        env.run_machine_state_controller_iteration().await;

        let machine = get_machine_by_id(&pool, &machine_id).await?;
        assert!(matches!(
            machine.current_state(),
            ManagedHostState::BomValidating {
                bom_validating_state: BomValidating::SkuVerificationFailed(_)
            }
        ));

        Ok(())
    }

    /// Test 5.2: SKU replaced but no re-verification triggered → continues to Ready
    /// Conditions:
    /// - allow_allocation_on_validation_failure = false (standard mode)
    /// - auto_generate_missing_sku = * (doesn't matter - SKU exists, just mismatched)
    /// - machine is progressing to Ready state, SKU is replaced with mismatched one in DB
    /// - No explicit re-verification is triggered (no call to update_sku_status_verify_request_time)
    /// Expected: machine continues to Ready (passive SKU data changes don't trigger validation or block state transitions)
    /// Key insight: SKU validation is explicit/on-demand, not triggered by data modifications
    #[crate::sqlx_test]
    async fn test_continues_to_ready_when_verification_fails(
        pool: sqlx::PgPool,
    ) -> Result<(), eyre::Error> {
        let env = create_test_env_for_bom_validation(pool.clone(), false, None, false).await;

        let mh = create_managed_host(&env).await;
        let machine_id = mh.host().id;

        let mut txn = pool.txn_begin().await?;
        let machine = mh.host().db_machine(&mut txn).await;
        let current_sku_id = machine.config.hw_sku.clone().unwrap();

        // Assign a mismatched SKU
        assign_mismatched_sku(&mut txn, &machine_id, &current_sku_id).await?;
        txn.commit().await?;

        // Run state controller without triggering re-verification - machine should continue to Ready
        env.run_machine_state_controller_iteration().await;
        env.run_machine_state_controller_iteration_until_state_matches(
            &machine_id,
            20,
            ManagedHostState::Ready,
        )
        .await;

        let machine = get_machine_by_id(&pool, &machine_id).await?;

        // Should reach Ready state despite SKU mismatch
        assert_eq!(machine.current_state(), &ManagedHostState::Ready);

        Ok(())
    }

    /// Test 5.3: A host with mismatched SKU hardware proceeds to machine validation.
    /// Conditions:
    /// - `allow_allocation_on_validation_failure = true`
    /// - `auto_generate_missing_sku = false`
    /// - the assigned SKU's CPU count does not match the host
    /// Expected: one `VerifyingSku` iteration persists `RebootHost` with the
    /// discovery validation ID and a validation run with `Discovery` context.
    #[crate::sqlx_test]
    async fn test_allow_allocation_proceeds_despite_sku_mismatch(
        pool: sqlx::PgPool,
    ) -> Result<(), eyre::Error> {
        let env = create_test_env_for_bom_validation(pool.clone(), true, None, false).await;

        let mut txn = pool.txn_begin().await?;
        let mut mismatched_sku: Sku = serde_json::from_str(SKU_DATA)?;
        mismatched_sku.components.cpus[0].count += 1;
        db::sku::create(&mut txn, &mismatched_sku).await?;
        txn.commit().await?;

        let verifying_sku = ManagedHostState::BomValidating {
            bom_validating_state: BomValidating::VerifyingSku(BomValidatingContext {
                machine_validation_context: Some(MachineValidationContext::Discovery),
                ..BomValidatingContext::default()
            }),
        };
        let managed_host_config =
            ManagedHostConfig::default().with_expected_state(verifying_sku.clone());
        let mut txn = pool.txn_begin().await?;
        db::expected_machine::create(
            &mut txn,
            ExpectedMachine {
                id: None,
                bmc_mac_address: managed_host_config.bmc_mac_address,
                data: ExpectedMachineData {
                    bmc_username: "admin".to_string(),
                    bmc_password: "password".to_string(),
                    serial_number: "1234567890".to_string(),
                    fallback_dpu_serial_numbers: vec![],
                    metadata: Metadata::new_with_default_name(),
                    sku_id: Some(mismatched_sku.id.clone()),
                    default_pause_ingestion_and_poweron: None,
                    interfaces: vec![],
                    rack_id: None,
                    dpf_enabled: Some(true),
                    bmc_ip_address: None,
                    bmc_retain_credentials: None,
                    dpu_policy: Default::default(),
                    bmc_ip_allocation: Default::default(),
                    host_lifecycle_profile: Default::default(),
                    server_name: None,
                    replace_dpu_loopbacks: false,
                },
            },
        )
        .await?;
        txn.commit().await?;

        let mh = create_managed_host_with_config(&env, managed_host_config).await;
        let machine_id = mh.host().id;

        let machine = get_machine_by_id(&pool, &machine_id).await?;
        assert_eq!(machine.current_state(), &verifying_sku);
        assert_eq!(machine.config.hw_sku.as_ref(), Some(&mismatched_sku.id));
        assert!(machine.discovery_machine_validation_id.is_none());

        let assigned_sku = db::sku::find(&pool, std::slice::from_ref(&mismatched_sku.id))
            .await?
            .pop()
            .expect("assigned SKU should exist");
        let actual_sku = db::sku::generate_sku_from_machine_at_version(
            &pool,
            &machine_id,
            assigned_sku.schema_version,
        )
        .await?;
        // Both matching SKUs and allowed mismatches reach `RebootHost`;
        // prove the mismatch first.
        assert_eq!(
            model::sku::diff_skus(&actual_sku, &assigned_sku),
            ["Number of CPUs (1) does not match expected (2)"]
        );

        env.run_machine_state_controller_iteration().await;

        let machine = get_machine_by_id(&pool, &machine_id).await?;
        let validation_id = machine
            .discovery_machine_validation_id
            .expect("discovery validation ID should be persisted");
        assert_eq!(
            machine.current_state(),
            &ManagedHostState::Validation {
                validation_state: ValidationState::MachineValidation {
                    machine_validation: MachineValidatingState::RebootHost { validation_id },
                },
            }
        );
        let validation = db::machine_validation::find_by_id(&pool, &validation_id).await?;
        assert_eq!(validation.machine_id, machine.id);
        assert_eq!(validation.context.as_deref(), Some("Discovery"));

        Ok(())
    }

    /// Test 6.1: Auto-matching SKU for second machine
    /// Conditions:
    /// - allow_allocation_on_validation_failure = false (testing standard state machine flow from WaitingForSkuAssignment)
    /// - auto_generate_missing_sku = false
    /// - first machine has SKU assigned
    /// - second machine has identical hardware
    /// Expected: second machine automatically gets assigned the same SKU
    #[crate::sqlx_test]
    async fn test_auto_match_sku(pool: sqlx::PgPool) -> Result<(), eyre::Error> {
        let env = create_test_env_for_bom_validation(pool.clone(), false, None, false).await;
        let managed_host_config =
            ManagedHostConfig::default().with_expected_state(ManagedHostState::BomValidating {
                bom_validating_state: BomValidating::WaitingForSkuAssignment(
                    BomValidatingContext {
                        machine_validation_context: Some(MachineValidationContext::Discovery),
                        ..BomValidatingContext::default()
                    },
                ),
            });

        let mh = create_managed_host_with_config(&env, managed_host_config).await;
        let machine_id = mh.host().id;

        let mut txn = pool.txn_begin().await?;

        let actual_sku = db::sku::generate_sku_from_machine(txn.as_mut(), &machine_id).await?;
        db::sku::create(&mut txn, &actual_sku).await?;

        db::machine::assign_sku(&mut txn, &machine_id, &actual_sku.id).await?;

        txn.commit().await?;

        // once the sku is assigned, the state machine should move to update inventory before it verifies it.
        env.run_machine_state_controller_iteration().await;

        let machine = mh.host().db_machine(&pool).await;
        assert!(matches!(
            machine.current_state(),
            ManagedHostState::BomValidating {
                bom_validating_state: BomValidating::UpdatingInventory(_)
            }
        ));

        let expected_sku_id = machine.config.hw_sku.unwrap();

        // A new machine with the same hardware is automatically assigned the above
        // sku and moves on.

        let mh2 = create_managed_host(&env).await;

        let machine2 = mh2.host().db_machine(&pool).await;

        assert_eq!(machine2.config.hw_sku, Some(expected_sku_id));

        Ok(())
    }

    /// Test 6.2: SKU replacement triggers re-verification
    /// Conditions:
    /// - allow_allocation_on_validation_failure = false (standard mode)
    /// - auto_generate_missing_sku = false
    /// - machine has assigned SKU
    /// - SKU components are replaced
    /// Expected: replacement remains pending on the newer Ready revision even
    /// when the Core that wrote that revision has a faster clock.
    #[crate::sqlx_test]
    async fn test_replace_triggers_verify(pool: sqlx::PgPool) -> Result<(), eyre::Error> {
        let env = create_test_env_for_bom_validation(pool.clone(), false, None, false).await;
        let (machine_id, _dpu_id) = create_managed_host(&env).await.into();

        // The SKU should have been auto-created and assigned by create_managed_host when BOM validation is enabled
        let machine = db::machine::find(
            &pool,
            ObjectFilter::One(machine_id),
            MachineSearchConfig::default(),
        )
        .await?
        .pop()
        .unwrap();

        let sku_id = machine
            .config
            .hw_sku
            .clone()
            .expect("SKU should have been assigned");
        let mut actual_sku = db::sku::find(&pool, std::slice::from_ref(&sku_id))
            .await?
            .pop()
            .expect("SKU should exist");

        let original_verify_time = machine.status.hw_sku.map(|s| s.verify_request_time);
        assert_eq!(machine.config.hw_sku.unwrap(), actual_sku.id);

        let mut txn = pool.txn_begin().await?;

        actual_sku.components.cpus[0].thread_count *= 2;
        let replace = db::sku::replace(&mut txn, &actual_sku);
        transition_ready_while_sku_request_waits(
            &pool,
            &machine_id,
            &ManagedHostState::Ready,
            replace,
        )
        .await?;

        txn.commit().await?;

        let machine = db::machine::find(
            &pool,
            ObjectFilter::One(machine_id),
            MachineSearchConfig::default(),
        )
        .await?
        .pop()
        .unwrap();

        assert!(machine.is_sku_verification_requested());
        let replace_verify_time = machine.status.hw_sku.map(|s| s.verify_request_time);

        assert_ne!(original_verify_time, replace_verify_time);

        env.run_machine_state_controller_iteration().await;

        let machine = db::machine::find(
            &pool,
            ObjectFilter::One(machine_id),
            MachineSearchConfig::default(),
        )
        .await?
        .pop()
        .unwrap();

        assert!(matches!(
            machine.current_state(),
            ManagedHostState::BomValidating { .. }
        ));
        assert!(!machine.is_sku_verification_requested());

        Ok(())
    }

    /// Test 6.3: Auto-matching SKU after unassign with retained SKU status
    /// Conditions:
    /// - allow_allocation_on_validation_failure = false (standard mode)
    /// - auto_generate_missing_sku = false
    /// - Machine reaches Ready with auto-matched SKU
    /// - SKU is unassigned while hw_sku_status retains a verification request
    /// Expected: Machine re-enters BOM validation flow and successfully re-matches the same SKU
    #[crate::sqlx_test]
    async fn test_auto_match_after_unassign(pool: sqlx::PgPool) -> Result<(), eyre::Error> {
        let env = create_test_env_for_bom_validation(
            pool.clone(),
            false,
            Some(Duration::from_secs(10)),
            false,
        )
        .await;

        let (machine_id, _dpu_id) = create_managed_host(&env).await.into();

        let machine = db::machine::find(
            &pool,
            ObjectFilter::One(machine_id),
            MachineSearchConfig::default(),
        )
        .await?
        .pop()
        .unwrap();

        assert_eq!(machine.current_state(), &ManagedHostState::Ready);

        // The SKU should have been auto-created by create_managed_host when BOM validation is enabled
        let expected_sku_id = machine
            .config
            .hw_sku
            .clone()
            .expect("SKU should have been assigned");
        let expected_sku = db::sku::find(&pool, std::slice::from_ref(&expected_sku_id))
            .await?
            .pop()
            .expect("SKU should exist");

        // A new machine with the same hardware is automatically assigned the above
        // sku and moves on.

        let (machine_id, _dpu_id) = create_managed_host(&env).await.into();

        let mut txn = pool.txn_begin().await?;

        let machine = db::machine::find(
            txn.as_mut(),
            ObjectFilter::One(machine_id),
            MachineSearchConfig::default(),
        )
        .await?
        .pop()
        .unwrap();

        assert_eq!(machine.config.hw_sku, Some(expected_sku.id.clone()));
        assert_eq!(machine.current_state(), &ManagedHostState::Ready);

        db::machine::update_sku_status_verify_request_time(&mut txn, &machine_id).await?;
        db::machine::unassign_sku(&mut txn, &machine_id).await?;
        txn.commit().await?;

        // Wait for machine to leave Ready and enter UpdatingInventory
        env.run_machine_state_controller_iteration_until_state_condition(
            &machine_id,
            10,
            |machine| {
                matches!(
                    machine.current_state(),
                    ManagedHostState::BomValidating {
                        bom_validating_state: BomValidating::UpdatingInventory(_)
                    }
                )
            },
        )
        .await;

        // Small delay to ensure discovery time will be after state transition timestamp
        tokio::time::sleep(tokio::time::Duration::from_millis(10)).await;

        // Update discovery time to satisfy the inventory freshness check
        let mut txn = pool.txn_begin().await.unwrap();
        db::machine::update_discovery_time(&machine_id, &mut txn)
            .await
            .unwrap();
        txn.commit().await.unwrap();

        // Now machine should progress through MatchingSku -> VerifyingSku -> Ready
        env.run_machine_state_controller_iteration_until_state_condition(
            &machine_id,
            10,
            |machine| machine.current_state() == &ManagedHostState::Ready,
        )
        .await;

        let machine = db::machine::find(
            &pool,
            ObjectFilter::One(machine_id),
            MachineSearchConfig::default(),
        )
        .await?
        .pop()
        .unwrap();

        assert_eq!(machine.config.hw_sku, Some(expected_sku.id));
        assert_eq!(machine.current_state(), &ManagedHostState::Ready);

        Ok(())
    }

    /// Test 7.1: SKU Version Compatibility
    /// Conditions:
    /// - allow_allocation_on_validation_failure = false (testing standard state machine flow from SkuMissing state)
    /// - auto_generate_missing_sku = false
    /// - tests multiple SKU schema versions
    /// Expected: SKU version compatibility and backward compatibility work correctly
    #[crate::sqlx_test]
    async fn test_match_all_sku_versions(pool: sqlx::PgPool) -> Result<(), eyre::Error> {
        let env = create_test_env_for_bom_validation(pool.clone(), false, None, false).await;
        let (machine_id, _dpu_id) = create_managed_host(&env).await.into();

        for old_sku_version in 0..CURRENT_SKU_VERSION {
            test_match_sku_versions(&env, machine_id, old_sku_version).await?;
        }
        Ok(())
    }

    #[test]
    fn test_thread_differences() -> Result<(), eyre::Error> {
        let rpc_sku1: rpc::forge::Sku = serde_json::de::from_str(FULL_SKU_DATA)?;
        let mut rpc_sku2: rpc::forge::Sku = serde_json::de::from_str(FULL_SKU_DATA)?;

        let sku1 = rpc_sku1.into();
        let sku2 = rpc_sku2.clone().into();

        let diffs = model::sku::diff_skus(&sku1, &sku2);
        assert!(diffs.is_empty());

        rpc_sku2.components.as_mut().unwrap().cpus[0].thread_count *= 2;
        let sku2 = rpc_sku2.into();

        let diffs = model::sku::diff_skus(&sku1, &sku2);
        assert!(!diffs.is_empty());

        Ok(())
    }

    #[crate::sqlx_test]
    async fn test_find_machine_ids_by_sku_ids(pool: sqlx::PgPool) -> Result<(), eyre::Error> {
        let env = create_test_env_for_bom_validation(pool.clone(), false, None, false).await;
        let (machine_id, _dpu_id) = create_managed_host(&env).await.into();

        let machine = db::machine::find(
            &pool,
            ObjectFilter::One(machine_id),
            MachineSearchConfig::default(),
        )
        .await?
        .pop()
        .unwrap();
        let assigned_sku_id = machine.config.hw_sku.unwrap();
        // Make a new sku, using the assigned sku as a base and renaming it "unassigned-sku" (and
        // bump its cpu count.)
        let unassigned_sku = pool
            .with_txn({
                let assigned_sku_id = assigned_sku_id.clone();
                |txn| {
                    async move {
                        let mut unassigned_sku =
                            db::sku::find(txn.as_mut(), std::slice::from_ref(&assigned_sku_id))
                                .await?
                                .remove(0);
                        unassigned_sku.id = "unassigned-sku".to_string();
                        unassigned_sku.components.cpus[0].count += 1;
                        db::sku::create(txn, &unassigned_sku).await?;
                        Ok::<_, DatabaseError>(unassigned_sku)
                    }
                    .boxed()
                }
            })
            .await??;

        let sku_ids = vec![assigned_sku_id.clone(), unassigned_sku.id.clone()];
        let machine_ids_by_sku_ids =
            db::machine::find_machine_ids_by_sku_ids(&pool, &sku_ids).await?;

        assert_eq!(machine_ids_by_sku_ids.len(), 2);

        let assigned_sku_machine_ids = machine_ids_by_sku_ids.get(&assigned_sku_id).unwrap();
        assert_eq!(assigned_sku_machine_ids.len(), 1);
        assert!(assigned_sku_machine_ids.contains(&machine_id));

        let unassigned_sku_machine_ids = machine_ids_by_sku_ids.get(&unassigned_sku.id).unwrap();
        assert!(unassigned_sku_machine_ids.is_empty());

        Ok(())
    }

    #[crate::sqlx_test(fixtures("create_sku"))]
    pub(in crate::tests) fn test_sku_metadata_update(
        pool: sqlx::PgPool,
    ) -> Result<(), Box<dyn std::error::Error>> {
        let mut txn = pool.txn_begin().await?;

        db::sku::update_metadata(
            &mut txn,
            "sku1".to_string(),
            Some("new description".to_string()),
            Some("fancy device".to_string()),
        )
        .await?;

        let sku = db::sku::find(&mut txn, &["sku1".to_string()])
            .await?
            .pop()
            .unwrap();

        assert_eq!(&sku.description, "new description");
        assert_eq!(&sku.device_type.unwrap(), "fancy device");

        Ok(())
    }

    #[crate::sqlx_test(fixtures("create_sku"))]
    pub(in crate::tests) fn test_sku_metadata_update_description(
        pool: sqlx::PgPool,
    ) -> Result<(), Box<dyn std::error::Error>> {
        let mut txn = pool.txn_begin().await?;

        db::sku::update_metadata(
            &mut txn,
            "sku1".to_string(),
            Some("new description".to_string()),
            None,
        )
        .await?;

        let sku = db::sku::find(&mut txn, &["sku1".to_string()])
            .await?
            .pop()
            .unwrap();

        assert_eq!(&sku.description, "new description");
        assert_eq!(sku.device_type, Some("device_type".to_string()));

        db::sku::update_metadata(
            &mut txn,
            "sku1".to_string(),
            Some("old description".to_string()),
            Some("old device".to_string()),
        )
        .await?;

        db::sku::update_metadata(
            &mut txn,
            "sku1".to_string(),
            Some("really new description".to_string()),
            None,
        )
        .await?;

        let sku = db::sku::find(&mut txn, &["sku1".to_string()])
            .await?
            .pop()
            .unwrap();

        assert_eq!(&sku.description, "really new description");
        assert_eq!(&sku.device_type.unwrap(), "old device");

        Ok(())
    }

    #[crate::sqlx_test(fixtures("create_sku"))]
    pub(in crate::tests) fn test_sku_metadata_update_device_type(
        pool: sqlx::PgPool,
    ) -> Result<(), Box<dyn std::error::Error>> {
        let mut txn = pool.txn_begin().await?;

        db::sku::update_metadata(
            &mut txn,
            "sku1".to_string(),
            None,
            Some("new device type".to_string()),
        )
        .await?;

        let sku = db::sku::find(&mut txn, &["sku1".to_string()])
            .await?
            .pop()
            .unwrap();

        assert_eq!(&sku.description, "test description");
        assert_eq!(&sku.device_type.unwrap(), "new device type");

        Ok(())
    }

    #[crate::sqlx_test(fixtures("create_sku"))]
    pub(in crate::tests) fn test_sku_metadata_update_invalid(
        pool: sqlx::PgPool,
    ) -> Result<(), Box<dyn std::error::Error>> {
        let mut txn = pool.txn_begin().await?;

        let result = db::sku::update_metadata(&mut txn, "sku1".to_string(), None, None).await;

        assert!(result.is_err());
        Ok(())
    }

    #[crate::sqlx_test(fixtures("create_sku"))]
    pub(in crate::tests) fn test_sku_replace(
        pool: sqlx::PgPool,
    ) -> Result<(), Box<dyn std::error::Error>> {
        let mut txn = pool.txn_begin().await?;
        let sku_id = "sku1".to_string();
        let original_sku = db::sku::find(&mut txn, std::slice::from_ref(&sku_id))
            .await?
            .remove(0);
        let original_sku_json = serde_json::ser::to_string_pretty(&original_sku)?;
        tracing::info!(original_sku_json, "original");

        let rpc_sku: rpc::forge::Sku = serde_json::de::from_str(FULL_SKU_DATA)?;
        let replacement_sku: Sku = rpc_sku.into();
        let replacement_sku_json = serde_json::ser::to_string_pretty(&replacement_sku)?;
        tracing::info!(replacement_sku_json, "replacment");

        let mut expected_sku = Sku {
            schema_version: CURRENT_SKU_VERSION,
            components: replacement_sku.components,
            ..original_sku
        };

        let returned_sku = db::sku::replace(&mut txn, &expected_sku).await?;

        let returned_sku_json = serde_json::ser::to_string_pretty(&returned_sku)?;

        let mut actual_sku = db::sku::find(&mut txn, &[sku_id]).await?.remove(0);

        // cheat the created timestamp; preserve the persisted replacement timestamp for comparison
        actual_sku.created = expected_sku.created;
        expected_sku.updated = actual_sku.updated;

        let expected_sku_json = serde_json::ser::to_string_pretty(&expected_sku)?;
        let actual_sku_json = serde_json::ser::to_string_pretty(&actual_sku)?;

        assert_eq!(actual_sku_json, returned_sku_json);
        assert_eq!(actual_sku_json, expected_sku_json);

        let mut invalid_sku = expected_sku.clone();
        invalid_sku.device_type = Some("x".repeat(257));
        let error = db::sku::replace(&mut txn, &invalid_sku)
            .await
            .expect_err("overlong device type must fail the SKU update");
        let DatabaseError::Sqlx(annotated) = &error else {
            panic!("expected SQLx update error, got {error:?}");
        };
        let source = annotated
            .source
            .as_database_error()
            .expect("SKU update should retain the PostgreSQL error");
        assert_eq!(source.code().as_deref(), Some("22001"));
        assert!(annotated.to_string().contains("replace sku: update"));

        let saved_sku = db::sku::find(&mut txn, std::slice::from_ref(&expected_sku.id))
            .await?
            .remove(0);
        assert_eq!(
            serde_json::ser::to_string_pretty(&saved_sku)?,
            returned_sku_json
        );

        Ok(())
    }

    #[crate::sqlx_test]
    async fn test_sku_replace_rejects_exact_anchored_pci_definition(
        pool: sqlx::PgPool,
    ) -> Result<(), eyre::Error> {
        #[derive(Debug)]
        enum Replacement {
            Full,
            Components,
        }

        let rpc_sku: rpc::forge::Sku = serde_json::de::from_str(FULL_SKU_DATA)?;
        let mut sku: Sku = rpc_sku.into();
        let storage = &mut sku.components.storage[0];
        storage.pci_patterns = vec![r"^/devices/pci0000:00/0000:64:00\.0/nvme$".to_string()];

        let mut target = sku.clone();
        target.id = "anchored-pci-replacement-target".to_string();
        target.components.chassis.model = "different chassis".to_string();
        let mut txn = pool.txn_begin().await?;
        db::sku::create(&mut txn, &sku).await?;
        db::sku::create(&mut txn, &target).await?;
        let original_target = db::sku::find(&mut txn, std::slice::from_ref(&target.id))
            .await?
            .pop()
            .expect("replacement target should exist");
        txn.commit().await?;

        let replacement = Sku {
            id: target.id.clone(),
            description: "rejected description".to_string(),
            device_type: Some("rejected device type".to_string()),
            ..sku.clone()
        };
        for method in [Replacement::Full, Replacement::Components] {
            let mut txn = pool.txn_begin().await?;
            // An anchored pattern cannot match its own text as a discovered path.
            assert!(
                db::sku::find_matching(&mut txn, &replacement)
                    .await?
                    .is_none()
            );
            let result = match method {
                Replacement::Full => db::sku::replace(&mut txn, &replacement).await,
                Replacement::Components => {
                    db::sku::replace_components(
                        &mut txn,
                        SkuComponentsReplacement {
                            id: replacement.id.clone(),
                            components: replacement.components.clone(),
                            schema_version: replacement.schema_version,
                            description: Some(replacement.description.clone()),
                            device_type: replacement.device_type.clone(),
                        },
                    )
                    .await
                }
            };
            let error = result.expect_err("an exact anchored PCI definition must be rejected");
            assert_eq!(
                error.to_string(),
                format!(
                    "argument is invalid: Specified SKU matches SKU with ID: {}",
                    sku.id
                ),
                "{method:?}"
            );
            // Commit so any write escaping rejection is visible to the saved-target check.
            txn.commit().await?;

            let saved_target = db::sku::find(&pool, std::slice::from_ref(&target.id))
                .await?
                .pop()
                .expect("rejected replacement should retain its target");
            assert_eq!(
                serde_json::to_value(saved_target)?,
                serde_json::to_value(&original_target)?,
                "{method:?}"
            );
        }
        Ok(())
    }

    #[crate::sqlx_test(fixtures("create_sku"))]
    async fn test_replace_sku_components_preserves_concurrent_metadata(
        pool: sqlx::PgPool,
    ) -> Result<(), eyre::Error> {
        use rpc::forge::forge_server::Forge;

        let env = create_test_env(pool.clone()).await;
        let sku_id = "sku1".to_string();
        let mut sku = db::sku::find(&pool, std::slice::from_ref(&sku_id))
            .await?
            .pop()
            .expect("fixture SKU should exist");
        sku.components.chassis.model = "replacement chassis".to_string();
        let request = rpc::forge::ReplaceSkuComponentsRequest {
            sku_id: sku_id.clone(),
            components: Some(sku.components.into()),
            schema_version: CURRENT_SKU_VERSION,
            description: None,
            device_type: None,
        };

        let mut metadata_txn = pool.txn_begin().await?;
        db::sku::update_metadata(
            &mut metadata_txn,
            sku_id.clone(),
            Some("concurrent description".to_string()),
            Some("concurrent device type".to_string()),
        )
        .await?;
        let metadata_pid: i32 = sqlx::query_scalar("SELECT pg_backend_pid()")
            .fetch_one(&mut *metadata_txn)
            .await?;

        let mut replacement =
            Box::pin(env.api.replace_sku_components(tonic::Request::new(request)));

        // Hold the metadata update uncommitted until the RPC reaches its write
        // lock. Reading metadata before that lock would overwrite this edit.
        tokio::select! {
            _ = wait_for_blocked_query(&pool, metadata_pid, "LOCK TABLE machine_skus") => {}
            result = &mut replacement => panic!("replacement completed before metadata committed: {result:?}"),
        }
        metadata_txn.commit().await?;
        let response = replacement.await?.into_inner();

        let saved_sku = db::sku::find(&pool, &[sku_id])
            .await?
            .pop()
            .expect("replaced SKU should exist");
        assert_eq!(saved_sku.description, "concurrent description");
        assert_eq!(
            saved_sku.device_type.as_deref(),
            Some("concurrent device type")
        );
        assert_eq!(saved_sku.components.chassis.model, "replacement chassis");
        assert_eq!(saved_sku.schema_version, CURRENT_SKU_VERSION);
        assert_eq!(
            response.description.as_deref(),
            Some(saved_sku.description.as_str())
        );
        assert_eq!(response.device_type, saved_sku.device_type);

        Ok(())
    }

    #[crate::sqlx_test(fixtures("create_sku"))]
    async fn test_replace_sku_components_updates_supplied_metadata(pool: sqlx::PgPool) {
        use carbide_test_support::Outcome::Yields;
        use carbide_test_support::{Case, check_cases_async};

        #[derive(Debug)]
        struct MetadataUpdate {
            description: Option<&'static str>,
            device_type: Option<&'static str>,
        }

        check_cases_async(
            [
                Case {
                    scenario: "description leaves device type unchanged",
                    input: MetadataUpdate {
                        description: Some("new description"),
                        device_type: None,
                    },
                    expect: Yields((
                        "new description".to_string(),
                        Some("device_type".to_string()),
                    )),
                },
                Case {
                    scenario: "device type leaves description unchanged",
                    input: MetadataUpdate {
                        description: None,
                        device_type: Some("new device type"),
                    },
                    expect: Yields((
                        "test description".to_string(),
                        Some("new device type".to_string()),
                    )),
                },
                Case {
                    scenario: "explicit empty values are saved",
                    input: MetadataUpdate {
                        description: Some(""),
                        device_type: Some(""),
                    },
                    expect: Yields((String::new(), Some(String::new()))),
                },
            ],
            |metadata| {
                let pool = &pool;
                async move {
                    let result = async {
                        let mut txn = pool.txn_begin().await?;
                        let sku = db::sku::find(&mut txn, &["sku1"])
                            .await?
                            .pop()
                            .expect("fixture SKU should exist");
                        db::sku::replace_components(
                            &mut txn,
                            SkuComponentsReplacement {
                                id: sku.id,
                                components: sku.components,
                                schema_version: CURRENT_SKU_VERSION,
                                description: metadata.description.map(str::to_string),
                                device_type: metadata.device_type.map(str::to_string),
                            },
                        )
                        .await?;
                        let saved_sku = db::sku::find(&mut txn, &["sku1"])
                            .await?
                            .pop()
                            .expect("replaced SKU should exist");
                        txn.rollback().await?;
                        Ok::<_, eyre::Error>((saved_sku.description, saved_sku.device_type))
                    }
                    .await;
                    result.map_err(|error| error.to_string())
                }
            },
        )
        .await;
    }

    #[crate::sqlx_test]
    async fn test_replace_sku_components_rejects_invalid_requests(
        pool: sqlx::PgPool,
    ) -> Result<(), eyre::Error> {
        use rpc::forge::forge_server::Forge;

        struct Case {
            scenario: &'static str,
            request: rpc::forge::ReplaceSkuComponentsRequest,
            expected_code: tonic::Code,
            expected_operator_code: &'static str,
            message_fragment: &'static str,
        }

        let env = create_test_env(pool).await;
        let sku: rpc::forge::Sku = serde_json::from_str(FULL_SKU_DATA)?;
        let request = rpc::forge::ReplaceSkuComponentsRequest {
            sku_id: "missing-sku".to_string(),
            components: sku.components,
            schema_version: CURRENT_SKU_VERSION,
            description: None,
            device_type: None,
        };
        // Place the raw Debug logger's byte cutoff inside a UTF-8 character.
        // ASCII padding keeps this independent of the Debug field-name lengths.
        let unsupported_schema = (0..3)
            .map(|padding| rpc::forge::ReplaceSkuComponentsRequest {
                sku_id: format!(
                    "{}{}",
                    "a".repeat(padding),
                    "界".repeat(rpc::MAX_ERR_MSG_SIZE as usize)
                ),
                schema_version: CURRENT_SKU_VERSION - 1,
                ..request.clone()
            })
            .find(|request| {
                !format!("{request:?}").is_char_boundary(rpc::MAX_ERR_MSG_SIZE as usize)
            })
            .expect("padding should place the cutoff inside a three-byte character");
        let mut unconstrained_storage = request.clone();
        let storage = &mut unconstrained_storage
            .components
            .as_mut()
            .expect("complete SKU should have components")
            .storage[0];
        storage.min_size_mb = None;
        storage.max_size_mb = None;
        storage.pci_patterns.clear();

        for case in [
            Case {
                scenario: "missing SKU",
                request,
                expected_code: tonic::Code::NotFound,
                expected_operator_code: "NICO-API-404",
                message_fragment: "SKU not found: missing-sku",
            },
            Case {
                scenario: "unsupported schema with Unicode request logging",
                request: unsupported_schema,
                expected_code: tonic::Code::InvalidArgument,
                expected_operator_code: "NICO-API-400",
                message_fragment: "SKU version is no longer supported",
            },
            Case {
                scenario: "unconstrained v5 storage",
                request: unconstrained_storage,
                expected_code: tonic::Code::InvalidArgument,
                expected_operator_code: "NICO-API-400",
                message_fragment: "has no size bounds or PCI patterns",
            },
        ] {
            let error = env
                .api
                .replace_sku_components(tonic::Request::new(case.request))
                .await
                .expect_err(case.scenario);
            assert_eq!(error.code(), case.expected_code, "{}", case.scenario);
            assert!(
                error.message().contains(case.message_fragment),
                "{}: {error}",
                case.scenario
            );
            assert_eq!(
                error
                    .metadata()
                    .get("nico-error-code")
                    .expect(case.scenario),
                case.expected_operator_code,
                "{}",
                case.scenario
            );
            assert!(
                error
                    .metadata()
                    .get("nico-error-text")
                    .expect(case.scenario)
                    .to_str()?
                    .contains(case.message_fragment),
                "{}",
                case.scenario
            );
        }

        Ok(())
    }

    #[crate::sqlx_test]
    async fn test_replace_sku_rejects_missing_target(
        pool: sqlx::PgPool,
    ) -> Result<(), eyre::Error> {
        use rpc::forge::forge_server::Forge;

        let env = create_test_env(pool.clone()).await;
        let sku_id = "missing-sku";
        let sku: rpc::forge::Sku = serde_json::from_str(FULL_SKU_DATA)?;
        let error = env
            .api
            .replace_sku(tonic::Request::new(rpc::forge::Sku {
                id: sku_id.to_string(),
                schema_version: CURRENT_SKU_VERSION,
                ..sku
            }))
            .await
            .expect_err("missing replacement target should be rejected");

        assert_eq!(error.code(), tonic::Code::NotFound);
        assert_eq!(error.message(), format!("SKU not found: {sku_id}"));
        assert!(
            db::sku::find(&pool, &[sku_id]).await?.is_empty(),
            "replacement must not create the missing SKU"
        );

        Ok(())
    }

    #[crate::sqlx_test]
    async fn test_replace_sku_returns_persisted_machine_associations(
        pool: sqlx::PgPool,
    ) -> Result<(), eyre::Error> {
        use rpc::forge::forge_server::Forge;

        #[derive(Debug)]
        enum Replacement {
            Full,
            Components,
        }

        let env = create_test_env(pool.clone()).await;
        let (machine_id, _dpu_id) = create_managed_host(&env).await.into();
        let machine_id: MachineId = machine_id.into();

        let (mut sku, mut original_verify_request_time) = {
            let mut txn = pool.txn_begin().await?;
            let sku = db::sku::generate_sku_from_machine(txn.as_mut(), &machine_id).await?;
            db::sku::create(&mut txn, &sku).await?;
            db::machine::assign_sku(&mut txn, &machine_id, &sku.id).await?;
            let machine =
                db::machine::find_one(txn.as_mut(), &machine_id, MachineSearchConfig::default())
                    .await?
                    .expect("assigned machine should exist");
            let verify_request_time = machine
                .status
                .hw_sku
                .and_then(|status| status.verify_request_time);
            txn.commit().await?;
            (sku, verify_request_time)
        };
        db::sku::update_metadata(
            pool.acquire().await?.as_mut(),
            sku.id.clone(),
            Some("saved description".to_string()),
            Some("saved device type".to_string()),
        )
        .await?;

        for replacement in [Replacement::Full, Replacement::Components] {
            // Both methods return the saved assignment and request SKU verification.
            // Component replacement also removes a populated CPU collection.
            match replacement {
                Replacement::Full => sku.components.cpus[0].thread_count *= 2,
                Replacement::Components => {
                    assert!(
                        !sku.components.cpus.is_empty(),
                        "fixture should have CPUs to remove"
                    );
                    sku.components.cpus.clear();
                }
            }
            let request = rpc::forge::Sku {
                description: None,
                device_type: None,
                associated_machine_ids: Vec::new(),
                ..sku.clone().into()
            };
            let expected_components = request.components.clone();
            let response = match replacement {
                Replacement::Full => env.api.replace_sku(tonic::Request::new(request)).await?,
                Replacement::Components => {
                    env.api
                        .replace_sku_components(tonic::Request::new(
                            rpc::forge::ReplaceSkuComponentsRequest {
                                sku_id: request.id,
                                components: request.components,
                                schema_version: request.schema_version,
                                description: None,
                                device_type: None,
                            },
                        ))
                        .await?
                }
            }
            .into_inner();

            assert_eq!(response.components, expected_components, "{replacement:?}");

            let saved_sku = db::sku::find(&pool, std::slice::from_ref(&sku.id))
                .await?
                .pop()
                .expect("replaced SKU should exist");
            // Full replacement clears omitted metadata. Component replacement
            // must preserve those empty and NULL values on the next iteration.
            assert_eq!(
                (
                    saved_sku.description.as_str(),
                    saved_sku.device_type.as_deref()
                ),
                ("", None),
                "{replacement:?}"
            );
            let expected_response = rpc::forge::Sku {
                associated_machine_ids: vec![machine_id],
                ..saved_sku.clone().into()
            };
            assert_eq!(response, expected_response, "{replacement:?}");

            let saved_machine =
                db::machine::find_one(&pool, &machine_id, MachineSearchConfig::default())
                    .await?
                    .expect("assigned machine should exist after replacement");
            assert_eq!(
                saved_machine.config.hw_sku.as_ref(),
                Some(&sku.id),
                "{replacement:?}"
            );
            let verify_request_time = saved_machine
                .status
                .hw_sku
                .and_then(|status| status.verify_request_time)
                .expect("replacement should request SKU verification");
            assert_ne!(
                Some(verify_request_time),
                original_verify_request_time,
                "{replacement:?}"
            );
            original_verify_request_time = Some(verify_request_time);
            sku = saved_sku;
        }

        let mut other_sku = sku.clone();
        other_sku.id = "other-sku".to_string();
        other_sku.components.chassis.model = "other chassis".to_string();
        let mut txn = pool.txn_begin().await?;
        db::sku::create(&mut txn, &other_sku).await?;
        txn.commit().await?;

        other_sku.components.chassis.vendor = "different informational vendor".to_string();
        let error = env
            .api
            .replace_sku_components(tonic::Request::new(
                rpc::forge::ReplaceSkuComponentsRequest {
                    sku_id: sku.id.clone(),
                    components: Some(other_sku.components.into()),
                    schema_version: CURRENT_SKU_VERSION,
                    description: Some("rejected description".to_string()),
                    device_type: Some("rejected device type".to_string()),
                },
            ))
            .await
            .expect_err("replacement must reject another SKU's components");
        assert_eq!(error.code(), tonic::Code::InvalidArgument);
        assert!(error.message().contains("other-sku"), "{error}");

        let saved_sku = db::sku::find(&pool, std::slice::from_ref(&sku.id))
            .await?
            .pop()
            .expect("rejected replacement should retain its SKU");
        assert_eq!(rpc::forge::Sku::from(saved_sku), rpc::forge::Sku::from(sku));
        let saved_machine =
            db::machine::find_one(&pool, &machine_id, MachineSearchConfig::default())
                .await?
                .expect("assigned machine should exist after rejected replacement");
        assert_eq!(
            saved_machine
                .status
                .hw_sku
                .and_then(|status| status.verify_request_time),
            original_verify_request_time,
            "rejected components must not request verification"
        );

        Ok(())
    }

    #[crate::sqlx_test]
    async fn test_sku_updates_use_transaction_timestamp(
        pool: sqlx::PgPool,
    ) -> Result<(), eyre::Error> {
        use rpc::forge::forge_server::Forge;

        let env = create_test_env(pool.clone()).await;
        let mut connection = pool.acquire().await?;
        let (machine_id, _) = create_managed_host(&env).await.into();
        let machine_id: MachineId = machine_id.into();

        let original_sku =
            db::sku::generate_sku_from_machine(connection.as_mut(), &machine_id).await?;
        db::sku::create(&mut connection, &original_sku).await?;

        let fetched = db::sku::find(connection.as_mut(), std::slice::from_ref(&original_sku.id))
            .await?
            .pop()
            .expect("created SKU should exist");
        assert_eq!(fetched.updated, Some(fetched.created));

        let mut txn = db::Transaction::begin_inner(connection.as_mut()).await?;
        let metadata_updated: chrono::DateTime<chrono::Utc> = sqlx::query_scalar("SELECT NOW()")
            .fetch_one(txn.as_pgconn())
            .await?;
        db::sku::update_metadata(
            txn.as_pgconn(),
            original_sku.id.clone(),
            Some("updated description".to_string()),
            None,
        )
        .await?;
        txn.commit().await?;

        let after_metadata =
            db::sku::find(connection.as_mut(), std::slice::from_ref(&original_sku.id))
                .await?
                .pop()
                .expect("SKU should exist after metadata update");
        assert_eq!(after_metadata.description, "updated description");
        assert_eq!(after_metadata.updated, Some(metadata_updated));

        let mut replace_req = original_sku.clone();
        replace_req.description = "replaced description".to_string();
        let mut txn = db::Transaction::begin_inner(connection.as_mut()).await?;
        let replacement_updated: chrono::DateTime<chrono::Utc> = sqlx::query_scalar("SELECT NOW()")
            .fetch_one(txn.as_pgconn())
            .await?;
        let replaced_sku = db::sku::replace(txn.as_pgconn(), &replace_req).await?;
        txn.commit().await?;
        assert_eq!(replaced_sku.description, "replaced description");
        assert_eq!(replaced_sku.created, fetched.created);
        assert_eq!(replaced_sku.updated, Some(replacement_updated));

        // Verify across gRPC boundary
        let rpc_res = env
            .api
            .find_skus_by_ids(tonic::Request::new(rpc::forge::SkusByIdsRequest {
                ids: vec![original_sku.id],
            }))
            .await?
            .into_inner();
        let rpc_sku = &rpc_res.skus[0];
        assert!(rpc_sku.created.is_some());
        assert_eq!(rpc_sku.updated, replaced_sku.updated.map(Into::into));

        Ok(())
    }

    #[crate::sqlx_test]
    async fn test_delete_sku_errors_and_committed_deletion(
        pool: sqlx::PgPool,
    ) -> Result<(), eyre::Error> {
        use carbide_test_support::Outcome::FailsWith;
        use carbide_test_support::{Case, check_cases_async};
        use rpc::forge::SkuIdList;
        use rpc::forge::forge_server::Forge;

        let env =
            create_test_env_with_overrides(pool.clone(), TestEnvOverrides::no_network_segments())
                .await;
        let api = &env.api;
        let sku: Sku = serde_json::from_str::<rpc::forge::Sku>(FULL_SKU_DATA)?.into();
        let mut txn = pool.txn_begin().await?;
        db::sku::create(&mut txn, &sku).await?;
        txn.commit().await?;

        check_cases_async(
            [
                Case {
                    scenario: "one nonempty missing ID",
                    input: vec!["missing-sku"],
                    expect: FailsWith((
                        tonic::Code::NotFound,
                        "SKU not found: missing-sku".to_string(),
                        Some("NICO-API-404".to_string()),
                    )),
                },
                Case {
                    scenario: "no IDs",
                    input: vec![],
                    expect: FailsWith((
                        tonic::Code::InvalidArgument,
                        "the SKU  does not exist".to_string(),
                        Some("NICO-API-400".to_string()),
                    )),
                },
                Case {
                    scenario: "one empty ID",
                    input: vec![""],
                    expect: FailsWith((
                        tonic::Code::InvalidArgument,
                        "the SKU  does not exist".to_string(),
                        Some("NICO-API-400".to_string()),
                    )),
                },
                Case {
                    scenario: "multiple missing IDs",
                    input: vec!["missing-sku", "other-missing-sku"],
                    expect: FailsWith((
                        tonic::Code::InvalidArgument,
                        "the SKU missing-sku does not exist".to_string(),
                        Some("NICO-API-400".to_string()),
                    )),
                },
            ],
            |ids| async move {
                api.delete_sku(tonic::Request::new(SkuIdList {
                    ids: ids.into_iter().map(str::to_string).collect(),
                }))
                .await
                .map(tonic::Response::into_inner)
                .map_err(|error| {
                    (
                        error.code(),
                        error.message().to_string(),
                        error
                            .metadata()
                            .get("nico-error-code")
                            .and_then(|value| value.to_str().ok())
                            .map(str::to_string),
                    )
                })
            },
        )
        .await;

        api.delete_sku(tonic::Request::new(SkuIdList {
            ids: vec![sku.id.clone()],
        }))
        .await?;

        assert!(
            db::sku::find(&pool, std::slice::from_ref(&sku.id))
                .await?
                .is_empty(),
            "successful handler deletion must be committed"
        );

        Ok(())
    }

    #[crate::sqlx_test]
    async fn test_delete_sku_in_use_reports_correct_machine_count(
        pool: sqlx::PgPool,
    ) -> Result<(), Box<dyn std::error::Error>> {
        use rpc::forge::SkuIdList;
        use rpc::forge::forge_server::Forge;

        let env = create_test_env(pool.clone()).await;
        let (machine_id_1, _dpu1) = create_managed_host(&env).await.into();
        let (machine_id_2, _dpu2) = create_managed_host(&env).await.into();

        let sku_id = {
            let mut txn = pool.txn_begin().await?;
            let sku = db::sku::generate_sku_from_machine(txn.as_mut(), &machine_id_1).await?;
            db::sku::create(&mut txn, &sku).await?;
            db::machine::assign_sku(&mut txn, &machine_id_1, &sku.id).await?;
            db::machine::assign_sku(&mut txn, &machine_id_2, &sku.id).await?;
            txn.commit().await?;
            sku.id
        };

        let err = env
            .api
            .delete_sku(tonic::Request::new(SkuIdList { ids: vec![sku_id] }))
            .await
            .expect_err("expected delete of in-use SKU to fail");

        assert_eq!(err.code(), tonic::Code::InvalidArgument);
        assert!(
            err.message().contains("in use by 2 machines"),
            "expected error to report 2 machines but got: {}",
            err.message()
        );

        Ok(())
    }
}
