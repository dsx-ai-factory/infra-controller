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

//! Which DPU each DPU serial belongs to, mirrored from inventory so that
//! validating a token never waits on the database.

use std::collections::hash_map::Entry;
use std::collections::{BTreeSet, HashMap};
use std::sync::Arc;
use std::time::Duration;

use arc_swap::ArcSwap;
use carbide_uuid::machine::DpuMachineId;
use sqlx::PgPool;
use tokio_util::sync::CancellationToken;

use crate::cfg::dsx_node_auth::NormalizedDpuSerial;

/// Time from a successful inventory read to the next. A DPU's serial is in
/// inventory before NICo registers it with DPF, and DPF then takes minutes to
/// provision it, so a new DPU is mirrored long before it presents a token.
/// Reads are never triggered by requests: a DPU whose serial does not resolve
/// keeps presenting valid tokens, and each would otherwise cost a full read.
const READ_INTERVAL: Duration = Duration::from_secs(60);

/// Time from a failed inventory read to the retry.
const RETRY_DELAY: Duration = Duration::from_secs(15);

/// Bound on one inventory read, including the wait for a database connection.
const LOAD_TIMEOUT: Duration = Duration::from_secs(30);

#[derive(Debug, thiserror::Error)]
enum LoadError {
    #[error(transparent)]
    Database(#[from] db::DatabaseError),
    #[error("reading DPU serials took longer than {} seconds", LOAD_TIMEOUT.as_secs())]
    Timeout,
}

/// The DPU machine registered under each DPU serial.
///
/// Empty until the first successful read, so every token is rejected until
/// then. A failed read keeps the result of the last successful one.
pub(super) struct DpuSerialDirectory {
    machines: ArcSwap<HashMap<NormalizedDpuSerial, DpuMachineId>>,
}

impl DpuSerialDirectory {
    pub(super) fn new() -> Self {
        Self {
            machines: ArcSwap::default(),
        }
    }

    /// Returns the one DPU registered under `serial`.
    pub(super) fn machine(&self, serial: &NormalizedDpuSerial) -> Option<DpuMachineId> {
        self.machines.load().get(serial).copied()
    }

    /// Keeps the directory current until `cancel_token` is cancelled.
    pub(super) async fn run(self: Arc<Self>, pool: PgPool, cancel_token: CancellationToken) {
        // Reported when it changes rather than on every read: the condition
        // lasts until an operator resolves it.
        let mut reported = BTreeSet::new();
        loop {
            let Some(result) = cancel_token.run_until_cancelled(self.load(&pool)).await else {
                return;
            };
            let delay = match result {
                Ok(ambiguous) => {
                    if ambiguous != reported {
                        report_ambiguous_serials(&ambiguous);
                        reported = ambiguous;
                    }
                    READ_INTERVAL
                }
                Err(error) => {
                    tracing::warn!(
                        target: "node_auth",
                        %error,
                        "node-auth: could not refresh DPU serials for DSX tokens; keeping the previous ones"
                    );
                    RETRY_DELAY
                }
            };
            if cancel_token
                .run_until_cancelled(tokio::time::sleep(delay))
                .await
                .is_none()
            {
                return;
            }
        }
    }

    /// Reads every DPU serial from inventory and replaces the directory.
    /// Returns the serials left out as ambiguous.
    async fn load(&self, pool: &PgPool) -> Result<BTreeSet<NormalizedDpuSerial>, LoadError> {
        let inventory = tokio::time::timeout(
            LOAD_TIMEOUT,
            db::machine_topology::find_dpu_product_serials(pool),
        )
        .await
        .map_err(|_| LoadError::Timeout)??;
        Ok(self.replace(inventory))
    }

    /// Replaces the directory with `inventory`, whose serials are as discovery
    /// recorded them. Returns the serials left out as ambiguous.
    ///
    /// A serial DPF cannot build an identity from is skipped: no token names
    /// it. A serial recorded for more than one DPU resolves to none of them,
    /// because a token carrying it does not say which DPU is calling.
    fn replace(&self, inventory: Vec<(DpuMachineId, String)>) -> BTreeSet<NormalizedDpuSerial> {
        let mut machines = HashMap::with_capacity(inventory.len());
        let mut ambiguous = BTreeSet::new();
        for (machine_id, recorded_serial) in inventory {
            let Some(serial) = NormalizedDpuSerial::from_inventory(&recorded_serial) else {
                continue;
            };
            if ambiguous.contains(&serial) {
                continue;
            }
            match machines.entry(serial) {
                Entry::Vacant(entry) => {
                    entry.insert(machine_id);
                }
                Entry::Occupied(entry) => {
                    ambiguous.insert(entry.remove_entry().0);
                }
            }
        }
        self.machines.store(Arc::new(machines));
        ambiguous
    }
}

/// Logs the current set of ambiguous serials.
fn report_ambiguous_serials(ambiguous: &BTreeSet<NormalizedDpuSerial>) {
    if ambiguous.is_empty() {
        tracing::info!(
            target: "node_auth",
            "node-auth: no DPU product serial is shared between DPUs any longer"
        );
        return;
    }
    let serials = ambiguous
        .iter()
        .map(ToString::to_string)
        .collect::<Vec<_>>()
        .join(",");
    tracing::warn!(
        target: "node_auth",
        ambiguous_serial_count = ambiguous.len(),
        %serials,
        "node-auth: DPUs that share a product serial cannot authenticate with DSX tokens"
    );
}

#[cfg(test)]
pub(super) mod test_support {
    use super::*;

    impl DpuSerialDirectory {
        /// A directory holding `inventory` that never reads the database.
        pub(in crate::dsx_node_auth) fn holding(inventory: &[(DpuMachineId, &str)]) -> Self {
            let directory = Self::new();
            directory.replace(
                inventory
                    .iter()
                    .map(|(machine_id, serial)| (*machine_id, serial.to_string()))
                    .collect(),
            );
            directory
        }
    }
}

#[cfg(test)]
mod tests {
    use carbide_test_support::{Check, check_values};
    use carbide_uuid::machine::{MachineId, MachineIdSource, MachineType};
    use model::machine::ManagedHostState;

    use super::*;

    fn dpu(index: u8) -> DpuMachineId {
        MachineId::new(
            MachineIdSource::ProductBoardChassisSerial,
            [index; 32],
            MachineType::Dpu,
        )
        .try_into()
        .expect("a DPU machine ID")
    }

    fn serial(serial: &str) -> NormalizedDpuSerial {
        NormalizedDpuSerial::from_inventory(serial).expect("test serial normalizes")
    }

    #[test]
    fn serials_resolve_to_exactly_one_dpu_or_none() {
        let directory = DpuSerialDirectory::new();
        let ambiguous = directory.replace(vec![
            (dpu(1), "MT2440600YYW".to_string()),
            (dpu(2), " mt2440600zzz ".to_string()),
            // The same serial in two spellings, and then a third time.
            (dpu(3), "MT0000000DUP".to_string()),
            (dpu(4), "mt0000000dup".to_string()),
            (dpu(5), "MT0000000DUP".to_string()),
            (dpu(6), "not a serial".to_string()),
        ]);
        assert_eq!(ambiguous, BTreeSet::from([serial("mt0000000dup")]));

        check_values(
            [
                Check {
                    scenario: "recorded in upper case",
                    input: "mt2440600yyw",
                    expect: Some(dpu(1)),
                },
                Check {
                    scenario: "recorded with surrounding whitespace",
                    input: "mt2440600zzz",
                    expect: Some(dpu(2)),
                },
                Check {
                    scenario: "recorded for three DPUs",
                    input: "mt0000000dup",
                    expect: None,
                },
                Check {
                    scenario: "never recorded",
                    input: "mt9999999999",
                    expect: None,
                },
            ],
            |input| directory.machine(&serial(input)),
        );
    }

    /// The directory is a mirror: a DPU removed from inventory stops
    /// resolving at the next read.
    #[test]
    fn a_later_read_replaces_the_directory() {
        let directory = DpuSerialDirectory::holding(&[(dpu(1), "MT1"), (dpu(2), "MT2")]);

        assert!(
            directory
                .replace(vec![(dpu(2), "MT2".to_string())])
                .is_empty()
        );

        assert_eq!(directory.machine(&serial("MT1")), None);
        assert_eq!(directory.machine(&serial("MT2")), Some(dpu(2)));
    }

    /// Inventory as discovery stores it resolves through the real query, and
    /// a read that fails leaves the directory as the last good read left it.
    #[crate::sqlx_test]
    async fn loads_from_inventory_and_keeps_it_when_a_read_fails(pool: PgPool) {
        let mut connection = pool.acquire().await.expect("a database connection");
        db::machine::create(
            &mut connection,
            None,
            &dpu(1).into(),
            ManagedHostState::Ready,
            None,
            1,
        )
        .await
        .expect("the DPU is created");
        sqlx::query("INSERT INTO machine_topologies (machine_id, topology) VALUES ($1, $2)")
            .bind(dpu(1))
            .bind(sqlx::types::Json(serde_json::json!({
                "discovery_data": {"Info": {"dmi_data": {"product_serial": "MT2440600YYW"}}},
            })))
            .execute(&mut *connection)
            .await
            .expect("the topology is recorded");
        drop(connection);
        let directory = DpuSerialDirectory::new();

        let ambiguous = directory.load(&pool).await.expect("inventory is read");
        assert!(ambiguous.is_empty());
        assert_eq!(directory.machine(&serial("mt2440600yyw")), Some(dpu(1)));

        pool.close().await;
        directory
            .load(&pool)
            .await
            .expect_err("a closed pool cannot be read");
        assert_eq!(directory.machine(&serial("mt2440600yyw")), Some(dpu(1)));
    }
}
