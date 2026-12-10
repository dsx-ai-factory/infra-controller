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

//! Reconciles expected interface declarations with persisted reservations.

use std::collections::HashSet;
use std::net::IpAddr;

use carbide_instrument::Instrumentation;
use db::TransactionVending as _;
use mac_address::MacAddress;
use model::expected_machine::{
    ExpectedInterface, ExpectedInterfaceIpAllocation, ExpectedMachine, ExpectedMachineRequest,
};
use model::machine_interface::InterfaceType;
use sqlx::PgPool;

use crate::expected_inventory::ExpectedInventory;

pub(super) struct ExpectedInterfaceReconciler {
    instrumentation: Instrumentation,
    database_connection: PgPool,
    retained_boot_interface_window: Option<chrono::Duration>,
}

impl db::TransactionVending for ExpectedInterfaceReconciler {
    #[track_caller]
    fn txn_begin(
        &self,
    ) -> impl Future<Output = Result<db::Transaction<'static>, db::DatabaseError>> {
        db::Transaction::begin_instrumented(&self.database_connection, &self.instrumentation)
    }
}

impl ExpectedInterfaceReconciler {
    pub(super) fn new(
        database_connection: PgPool,
        retained_boot_interface_window: Option<chrono::Duration>,
        instrumentation: Instrumentation,
    ) -> Self {
        Self {
            instrumentation,
            database_connection,
            retained_boot_interface_window,
        }
    }

    /// Applies fixed reservations and interface settings for unsuppressed expected inventory.
    pub(super) async fn reconcile(
        &self,
        expected: &ExpectedInventory,
        suppressed_bmc_macs: &HashSet<MacAddress>,
    ) {
        // Create initial Fixed reservations. DHCP inserts Retained allocations
        // as `Static`. Later inventory passes keep the existing allocation types.
        for expected_machine in &expected.machines {
            if suppressed_bmc_macs.contains(&expected_machine.bmc_mac_address) {
                tracing::info!(
                    bmc_mac_address = %expected_machine.bmc_mac_address,
                    "Skipping network reservation preallocation for suppressed expected machine",
                );
                continue;
            }

            // Compatibility columns may be the only Host BMC configuration on
            // rows created before the nested role existed. Resolve that one
            // declaration in memory, then skip any stored entry at the BMC
            // identity so Site Explorer applies its policy exactly once.
            let host_bmc = expected_machine.effective_host_bmc();
            try_apply_expected_interface(
                self,
                expected_machine,
                &host_bmc,
                self.retained_boot_interface_window,
            )
            .await;
            for nic in expected_machine.data.interfaces.iter().filter(|interface| {
                !interface.role.is_dpu_loopback()
                    && interface.mac_address != Some(expected_machine.bmc_mac_address)
            }) {
                try_apply_expected_interface(
                    self,
                    expected_machine,
                    nic,
                    self.retained_boot_interface_window,
                )
                .await;
            }
        }

        for expected_switch in &expected.switches {
            if suppressed_bmc_macs.contains(&expected_switch.bmc_mac_address) {
                tracing::info!(
                    bmc_mac_address = %expected_switch.bmc_mac_address,
                    "Skipping network reservation preallocation for suppressed expected switch",
                );
                continue;
            }

            if let Some(bmc_ip) = expected_switch.bmc_ip_address {
                try_preallocate_one(
                    &self.database_connection,
                    expected_switch.bmc_mac_address,
                    bmc_ip,
                    InterfaceType::Bmc,
                    "expected_switch BMC",
                    self.retained_boot_interface_window,
                )
                .await;
            }
            // NVOS static IP: handler-side validation pairs `nvos_ip_address` with
            // exactly one `nvos_interfaces` entry (the single wired NVOS port).
            // Re-check here, with the failure case being a
            // log and skip for this pass.
            if let Some(nvos_ip) = expected_switch.nvos_ip_address {
                match expected_switch.nvos_mac_addresses().as_slice() {
                    [nvos_mac] => {
                        try_preallocate_one(
                            &self.database_connection,
                            *nvos_mac,
                            nvos_ip,
                            InterfaceType::Data,
                            "expected_switch NVOS",
                            self.retained_boot_interface_window,
                        )
                        .await;
                    }
                    macs => {
                        tracing::warn!(
                            bmc_mac_address = %expected_switch.bmc_mac_address,
                            nvos_ip_address = %nvos_ip,
                            nvos_mac_address_count = macs.len(),
                            "Skipping NVOS preallocation: nvos_ip_address requires exactly one nvos_interfaces entry"
                        );
                    }
                }
            }
        }

        for expected_power_shelf in &expected.power_shelves {
            if suppressed_bmc_macs.contains(&expected_power_shelf.bmc_mac_address) {
                tracing::info!(
                    bmc_mac_address = %expected_power_shelf.bmc_mac_address,
                    "Skipping network reservation preallocation for suppressed expected power shelf",
                );
                continue;
            }

            if let Some(bmc_ip) = expected_power_shelf.bmc_ip_address {
                try_preallocate_one(
                    &self.database_connection,
                    expected_power_shelf.bmc_mac_address,
                    bmc_ip,
                    InterfaceType::Bmc,
                    "expected_power_shelf BMC",
                    self.retained_boot_interface_window,
                )
                .await;
            }
        }
    }
}

/// `try_preallocate_one` reconciles one generic fixed-address reservation in
/// its own transaction.
///
/// Site Explorer uses this for switch NVOS and switch/power-shelf BMC
/// configuration. ExpectedMachine interfaces use
/// [`try_apply_expected_interface`] because their role and segment guard also
/// need to be applied. Database operations are idempotent, and a failure is
/// logged without stopping the wider reconciliation pass.
///
/// This is `pub` so tests can drive a single (mac, ip, interface_type)
/// preallocation directly without needing to create a full `SiteExplorer`.
pub async fn try_preallocate_one(
    pool: &PgPool,
    mac: MacAddress,
    ip: IpAddr,
    interface_type: InterfaceType,
    kind: &'static str,
    retained_window: Option<chrono::Duration>,
) {
    let mut txn = match pool.txn_begin().await {
        Ok(t) => t,
        Err(error) => {
            tracing::warn!(
                %error,
                mac_address = %mac,
                ip_address = %ip,
                kind,
                "Site-explorer preallocation: txn_begin failed"
            );
            return;
        }
    };
    let result = match interface_type {
        InterfaceType::Bmc => {
            db::machine_interface::preallocate_bmc_machine_interface(
                txn.as_pgconn(),
                mac,
                ip,
                retained_window,
            )
            .await
        }
        InterfaceType::Data => {
            db::machine_interface::preallocate_machine_interface(
                txn.as_pgconn(),
                mac,
                ip,
                retained_window,
            )
            .await
        }
    };
    match result {
        Ok(()) => {
            if let Err(error) = txn.commit().await {
                tracing::warn!(
                    %error,
                    mac_address = %mac,
                    ip_address = %ip,
                    kind,
                    "Site-explorer preallocation: commit failed"
                );
            }
        }
        Err(error) => {
            tracing::warn!(
                %error,
                mac_address = %mac,
                ip_address = %ip,
                kind,
                "Site-explorer preallocation skipped"
            );
        }
    }
}

/// `try_apply_expected_interface` applies the allocation policy for one
/// configured or compatibility-derived expected interface.
///
/// Fixed reservations apply only before that family's first stateful
/// allocation. Explicit Fixed may supersede this MAC's parked reservation in
/// that same transaction. Dynamic, Retained and Preserved allocations are
/// created by DHCP, so none requires reconciliation here.
///
/// Each interface gets its own transaction so one invalid reservation cannot
/// stop Site Explorer from processing the remaining expected inventory.
///
/// The captured `expected_machine` must identify a stored row. Its declaration
/// is revalidated under a lock held through the address write and commit.
/// Deleted or changed declarations are skipped; the next inventory pass reads
/// the new configuration.
pub async fn try_apply_expected_interface(
    transactions: &impl db::TransactionVending,
    expected_machine: &ExpectedMachine,
    expected_interface: &ExpectedInterface,
    retained_window: Option<chrono::Duration>,
) {
    // Cerebro-only declarations are stored until name-to-MAC resolution is implemented.
    let Some(mac_address) = expected_interface.mac_address else {
        return;
    };
    if expected_interface.resolved_ip_allocation() != ExpectedInterfaceIpAllocation::Fixed {
        return;
    }
    let mut txn = match transactions.txn_begin().await {
        Ok(txn) => txn,
        Err(error) => {
            tracing::warn!(
                %error,
                mac_address = %mac_address,
                "Site-explorer expected-interface allocation: txn_begin failed"
            );
            return;
        }
    };

    // The inventory snapshot was read earlier. Keep this
    // lock through allocation so an edit or deletion cannot commit between
    // validating the declaration and writing a `Static` address.
    let current = match db::expected_machine::find_for_update(
        txn.as_pgconn(),
        &ExpectedMachineRequest {
            id: expected_machine.id,
            bmc_mac_address: None,
        },
    )
    .await
    {
        Ok(Some(current)) => current,
        Ok(None) => {
            txn.rollback_or_log("expected machine deleted before allocation")
                .await;
            return;
        }
        Err(error) => {
            tracing::warn!(
                %error,
                expected_machine_id = ?expected_machine.id,
                mac_address = %mac_address,
                "Site-explorer expected-interface allocation: configuration lookup failed"
            );
            txn.rollback_or_log("expected interface allocation lookup failed")
                .await;
            return;
        }
    };

    let declaration_matches = if mac_address == current.bmc_mac_address {
        current.effective_host_bmc() == *expected_interface
    } else {
        current.data.interfaces.contains(expected_interface)
    };
    // Replace-all can reuse an ID for a different BMC MAC. That must not
    // authorize a declaration captured for the previous owner.
    if current.bmc_mac_address != expected_machine.bmc_mac_address || !declaration_matches {
        tracing::debug!(
            expected_machine_id = ?expected_machine.id,
            mac_address = %mac_address,
            "Site-explorer expected-interface allocation: owner or declaration changed, skipping"
        );
        txn.rollback_or_log("expected owner or interface declaration changed before allocation")
            .await;
        return;
    }

    let result = async {
        if current.has_explicit_fixed_policy(expected_interface)
            && let Some(address) = expected_interface.fixed_ip
        {
            db::expected_machine::validate_fixed_address_owner(
                txn.as_pgconn(),
                current.bmc_mac_address,
                mac_address,
                address,
            )
            .await?;
        }
        db::machine_interface::preallocate_expected_machine_interface(
            txn.as_pgconn(),
            expected_interface,
            current
                .has_explicit_fixed_policy(expected_interface)
                .then_some(current.bmc_mac_address),
            retained_window,
        )
        .await
    }
    .await;

    match result {
        Ok(()) => {
            if let Err(error) = txn.commit().await {
                tracing::warn!(
                    %error,
                    mac_address = %mac_address,
                    "Site-explorer expected-interface allocation: commit failed"
                );
            }
        }
        Err(error) => {
            tracing::warn!(
                %error,
                mac_address = %mac_address,
                "Site-explorer expected-interface allocation skipped"
            );
        }
    }
}
