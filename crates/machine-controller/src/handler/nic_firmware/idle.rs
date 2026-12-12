// SPDX-FileCopyrightText: Copyright (c) 2026 NVIDIA CORPORATION & AFFILIATES. All rights reserved.
// SPDX-License-Identifier: Apache-2.0

//! Keep an idle host reserved when DPU maintenance must be followed by a NIC update.

use model::machine::HostMachine;
use model::machine::nic_firmware::idle::{AUTOMATIC_NIC_UPDATE_INITIATOR, NicFirmwareIdleUpdate};
use model::machine::nic_firmware::initial::{InitialNicFirmwareStage, NicFirmwarePreparation};

use crate::config::MachineStateHandlerSiteConfig;

/// Enroll the existing post-DPU host setup before releasing its maintenance slot.
/// The caller has locked and rechecked an unassigned Ready host, and records the
/// DPU start or transition in this transaction. Assigned DPU work never calls this.
/// Returns whether the host has a reserved NIC continuation. A policy blocker
/// leaves only Pending intent and does not change how classic DPU work starts.
///
/// # Arguments
/// * `txn` - Transaction holding the host row through the DPU reservation.
/// * `host` - Current unassigned Ready host under that lock.
/// * `site` - Existing enablement and platform qualification policy.
pub(in crate::handler) async fn continue_after_dpu(
    txn: &mut db::Transaction<'_>,
    host: &HostMachine,
    site: &MachineStateHandlerSiteConfig,
) -> db::DatabaseResult<bool> {
    if !site.firmware_global.nic_firmware_updates_enabled {
        return Ok(false);
    }
    let saved = db::nic_firmware::baseline::find(&mut *txn, host.id).await?;
    if saved.as_ref().is_some_and(|baseline| {
        matches!(
            baseline.idle_update,
            Some(NicFirmwareIdleUpdate::Started { .. })
        )
    }) {
        return Ok(true);
    }
    // A manually queued DPU update can start before the manager has seen the
    // changed NIC selection. Reserve its continuation only when retained
    // inventory and the normal qualification policy establish eligible work.
    let qualification =
        db::nic_firmware::initial::qualifies_idle_update(txn, host, |cards, changes| {
            site.firmware_global
                .initial_nic_firmware_options(
                    host,
                    cards.iter().map(|card| &card.resolution.entry.firmware),
                    changes,
                    &site.legacy_supernic_firmware_pairs,
                )
                .map(|_| ())
        })
        .await?;
    if matches!(qualification, Ok(false)) {
        return Ok(false);
    }
    let started_at = db::machine::database_now(&mut *txn).await?;
    if let Err(blocker) = qualification {
        let diagnostic = blocker.into_diagnostic();
        db::nic_firmware::baseline::update(txn, host.id, |baseline| {
            let pending =
                baseline
                    .idle_update
                    .get_or_insert_with(|| NicFirmwareIdleUpdate::Pending {
                        initiator: AUTOMATIC_NIC_UPDATE_INITIATOR.into(),
                        preparation: NicFirmwarePreparation {
                            requested_at: started_at,
                            retry_inventory_after: None,
                            preflight_inventory_received_at: None,
                            diagnostic: None,
                            targets: Vec::new(),
                            observed_dispatch: None,
                        },
                    });
            if let NicFirmwareIdleUpdate::Pending { preparation, .. } = pending {
                preparation.diagnostic = Some(diagnostic);
            }
        })
        .await?;
        return Ok(false);
    }
    db::nic_firmware::baseline::update(txn, host.id, |baseline| {
        let (initiator, requested_at) = match baseline.idle_update.take() {
            Some(NicFirmwareIdleUpdate::Pending {
                initiator,
                preparation,
            }) => (initiator, preparation.requested_at),
            Some(started @ NicFirmwareIdleUpdate::Started { .. }) => {
                baseline.idle_update = Some(started);
                return;
            }
            None => (AUTOMATIC_NIC_UPDATE_INITIATOR.to_string(), started_at),
        };
        baseline.idle_update = Some(NicFirmwareIdleUpdate::Started {
            initiator,
            requested_at,
            started_at,
        });
        baseline
            .initial_preparation
            .get_or_insert(InitialNicFirmwareStage::Discovery);
    })
    .await?;
    Ok(true)
}
