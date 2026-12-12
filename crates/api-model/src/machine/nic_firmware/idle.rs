// SPDX-FileCopyrightText: Copyright (c) 2026 NVIDIA CORPORATION & AFFILIATES. All rights reserved.
// SPDX-License-Identifier: Apache-2.0

//! Requests to apply configured NIC firmware while a host is unassigned.

use chrono::{DateTime, Utc};
use serde::{Deserialize, Serialize};

use super::initial::NicFirmwarePreparation;

/// Attribution for requests discovered by the machine update manager.
pub const AUTOMATIC_NIC_UPDATE_INITIATOR: &str = "AutomaticNicFirmwareUpdate";

/// A pending request does not reserve capacity or change the approved firmware.
/// The started marker retains one host slot through its existing controller
/// workflow; the operation and per-card progress remain in controller state.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "state", rename_all = "snake_case", deny_unknown_fields)]
pub enum NicFirmwareIdleUpdate {
    /// Read-only preparation on an idle Ready host. Allocation can withdraw it.
    Pending {
        /// Operator attribution or [`AUTOMATIC_NIC_UPDATE_INITIATOR`].
        initiator: String,
        /// Fresh inventory and lockdown evidence, resolved again at reservation.
        preparation: NicFirmwarePreparation,
    },
    /// Maintenance has reserved the host and must finish before allocation.
    Started {
        /// Attribution retained from the pending request.
        initiator: String,
        /// Original database request time, retained for operator status.
        requested_at: DateTime<Utc>,
        /// Database time when unassigned DPU or NIC maintenance reserved the host.
        started_at: DateTime<Utc>,
    },
}
